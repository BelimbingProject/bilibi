//! The Templates page (`/admin/templates`): a read-only list of every wording
//! template and print layout in the system, so a company can see which ones it
//! has not customised yet. It reads the template operations agents call
//! (`PageContracts::read`), so each read keeps its own capability checks, and it
//! has no editor: an AI assistant changes and renders templates. A print
//! layout's sample PDFs are the module's own downloads, rendered when opened:
//! one for a published revision and one for the packaged layout. No read
//! renders a PDF without a write: `base.templates.print.preview` stages an
//! artifact, which a read-only page event may not do, and previewing a given
//! layout text needs `base.templates.manage`. Both downloads authorize the
//! reader themselves.
use crate::{
    operations::{owner, slot_text, INSPECT},
    print::preview,
    Text,
};
use askama::Template;
use bilibi_agent_api::{page::PageContracts, Error as ContractError};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    inline::{InlineField, InlineLongText},
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, ActionLink, Alert, BuiltinColumn, Button, Card, Choice, ColumnsOutcome, Fact, Facts,
    FilterToolbar, FlexRow, FlexTable, Header, Html, IconButton, ListColumns, ListSpec, ListState,
    Modal, ModalWidth, Pagination, SectionHeading, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub(crate) const INDEX: &str = "/admin/templates";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 50,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([(
            "status".into(),
            bilibi_ui::Filter::one_of(&["all", "standard", "customised"], "all"),
        )]),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("templates list spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub contracts: Arc<PageContracts>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Wording,
    Print,
}

impl Kind {
    fn noun(self) -> &'static str {
        match self {
            Self::Wording => "Wording",
            Self::Print => "Print layout",
        }
    }
    fn view(self) -> &'static str {
        match self {
            Self::Wording => "View wording and preview",
            Self::Print => "View sample PDFs",
        }
    }
}

/// One published override of a template: where it applies and what it says.
#[derive(Clone)]
struct Version {
    /// The company's name, or "Workspace".
    place: String,
    company: Option<i64>,
    language: String,
    revision: i64,
    /// Published is not always used: a print layout made for an earlier
    /// contract version, or wording that can no longer be filled in, gives way
    /// to what it inherits.
    in_use: bool,
    wording: String,
    preview: Option<String>,
}

impl Version {
    fn label(&self) -> String {
        format!("{}, {}", self.place, self.language)
    }
}

#[derive(Clone)]
struct Row {
    id: String,
    key: String,
    kind: Kind,
    label: String,
    used_for: String,
    /// Platform-controlled wording nobody can customise.
    fixed: bool,
    versions: Vec<Version>,
}

impl Row {
    /// Customised means an override is in use, not only published.
    fn customised(&self) -> bool {
        self.versions.iter().any(|version| version.in_use)
    }

    fn status(&self) -> String {
        if self.fixed {
            return "Fixed".into();
        }
        let places = |in_use: bool| {
            self.versions
                .iter()
                .filter(|version| version.in_use == in_use)
                .map(Version::label)
                .collect::<Vec<_>>()
                .join("; ")
        };
        let (current, unused) = (places(true), places(false));
        let mut status = if current.is_empty() {
            "Standard".to_owned()
        } else {
            format!("Customised: {current}")
        };
        if !unused.is_empty() {
            status.push_str(&format!(" (customised but not in use: {unused})"));
        }
        status
    }
}

/// One version of the open template: a customised one or the standard one.
#[derive(Default)]
struct Block {
    label: String,
    note: &'static str,
    wording: String,
    preview: Option<String>,
    sample_pdf: Option<String>,
}

/// What the open view dialog shows: every version the Status cell names, then
/// the standard one.
struct Detail {
    title: String,
    blocks: Vec<Block>,
}

/// Every published override in an override read, by template key: the
/// workspace's first, then each company's by name.
fn versions(overrides: &Value, kind: Kind) -> BTreeMap<String, Vec<Version>> {
    let mut found: BTreeMap<String, Vec<Version>> = BTreeMap::new();
    for row in overrides.as_array().into_iter().flatten() {
        let (Some(key), Some(language), Some(revision)) = (
            row["key"].as_str(),
            row["language"].as_str(),
            row["revision"].as_i64(),
        ) else {
            continue;
        };
        found.entry(key.into()).or_default().push(Version {
            place: row["company_name"].as_str().unwrap_or("Workspace").into(),
            company: row["company_id"].as_i64(),
            language: language.into(),
            revision,
            in_use: match kind {
                Kind::Wording => !row["preview"].is_null(),
                Kind::Print => row["applicable"] == true,
            },
            wording: slot_text(&row["slots"]),
            preview: (!row["preview"].is_null()).then(|| slot_text(&row["preview"])),
        });
    }
    for list in found.values_mut() {
        list.sort_by_key(|version| {
            (
                version.company.is_some(),
                version.place.to_lowercase(),
                version.language.clone(),
            )
        });
    }
    found
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group() %}{% endcall %}{% call ui::page(id="templates-page") %}{{ header }}{{ help }}{{ toolbar }}{{ card }}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct View {
    header: Html,
    help: Html,
    toolbar: Html,
    card: Html,
    dialog: Html,
}

/// What the catalogue declares a wording template is for: its audience and,
/// when it declares one, its portal notice output.
fn wording_use(entry: &Value) -> String {
    let audience = match entry["audience"].as_str() {
        Some("staff") => Some("For staff"),
        Some("customer") => Some("For customers"),
        Some("anyone") => Some("For anyone"),
        _ => None,
    };
    let notice = entry["outputs"]
        .as_array()
        .is_some_and(|outputs| outputs.iter().any(|output| output == "portal_notice"))
        .then_some("Portal notice");
    audience
        .into_iter()
        .chain(notice)
        .collect::<Vec<_>>()
        .join(" · ")
}

struct Index {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows: Vec<Row>,
    detail: Option<Detail>,
    rows_changed: bool,
    shown: usize,
}

impl Index {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            // no table: the templates the installed modules declare in code
            columns: KeptColumns::later(
                views.clone(),
                "base-templates",
                ListColumns::mount(
                    "templates",
                    vec![
                        BuiltinColumn::new("label", "Label"),
                        BuiltinColumn::new("kind", "Type"),
                        BuiltinColumn::new("used_for", "Used for"),
                        BuiltinColumn::new("status", "Status"),
                    ],
                )
                .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows: Vec::new(),
            detail: None,
            rows_changed: true,
            shown: 0,
        })
    }

    async fn read(
        &self,
        db: &mut Db,
        scope: &Scope,
        operation: &str,
        input: &Value,
    ) -> Result<Value> {
        match self.pages.contracts.read(db, scope, operation, input).await {
            Ok(reply) => Ok(reply["result"].clone()),
            Err(ContractError::Backend(error)) => Err(error),
            Err(ContractError::Forbidden) => Err(Error::Forbidden),
            Err(ContractError::NotFound) => Err(Error::NotFound),
            Err(_) => Err(Error::Internal),
        }
    }

    /// Every template, wording and print layout, with its published overrides.
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.columns.ready(db, scope).await?;
        let none = json!({});
        let wording = self
            .read(db, scope, "base.templates.catalogue.list", &none)
            .await?;
        let overridden = self
            .read(db, scope, "base.templates.override.list", &none)
            .await?;
        let prints = self
            .read(db, scope, "base.templates.print.list", &none)
            .await?;
        let print_overridden = self
            .read(db, scope, "base.templates.print.overrides", &none)
            .await?;
        let (mut wording_custom, mut print_custom) = (
            versions(&overridden, Kind::Wording),
            versions(&print_overridden, Kind::Print),
        );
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
                fixed: entry["editable"] == false,
                versions: wording_custom.remove(key).unwrap_or_default(),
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
                used_for: String::new(),
                fixed: false,
                versions: print_custom.remove(key).unwrap_or_default(),
            });
        }
        rows.sort_by_key(|row| (row.label.to_lowercase(), row.id.clone()));
        self.rows = rows;
        Ok(())
    }

    /// Every version the Status cell names, from the same override reads,
    /// then the standard one in the base language.
    async fn inspect(&mut self, db: &mut Db, scope: &Scope, id: &str) -> Result<()> {
        let Some(row) = self.rows.iter().find(|row| row.id == id).cloned() else {
            return Ok(());
        };
        let templates = owner().map_err(|_| Error::Internal)?;
        let mut blocks = Vec::new();
        match row.kind {
            Kind::Wording => {
                let entry = templates.get(&row.key)?;
                for version in &row.versions {
                    blocks.push(Block {
                        label: version.label(),
                        note: if version.in_use {
                            ""
                        } else {
                            "This wording can no longer be filled in, so messages use the standard wording."
                        },
                        wording: version.wording.clone(),
                        preview: Some(
                            version
                                .preview
                                .clone()
                                .unwrap_or_else(|| "Preview unavailable".into()),
                        ),
                        ..Block::default()
                    });
                }
                // With no company, what the base language inherits is the
                // packaged wording.
                let input = json!({"key": row.key, "language": entry.base_language});
                let reply = self.read(db, scope, INSPECT, &input).await?;
                let standard = &reply["wording"]["inherited"];
                let language = standard["language"].as_str().unwrap_or(entry.base_language);
                blocks.push(Block {
                    label: format!("Standard, {language}"),
                    wording: slot_text(&standard["slots"]),
                    preview: serde_json::from_value::<Text>(standard["slots"].clone())
                        .ok()
                        .and_then(|text| entry.preview(&text).ok())
                        .map(|text| slot_text(&json!(text))),
                    ..Block::default()
                });
            }
            Kind::Print => {
                for version in &row.versions {
                    let mut block = Block {
                        label: version.label(),
                        ..Block::default()
                    };
                    if version.in_use {
                        block.sample_pdf = Some(preview::published_path(version.revision));
                    } else {
                        block.note = "Made for an earlier version of this document, so new documents do not use it.";
                    }
                    blocks.push(block);
                }
                let language = templates.print_contract(&row.key)?.base_language;
                blocks.push(Block {
                    label: format!("Standard, {language}"),
                    sample_pdf: Some(preview::standard_path(&row.key)),
                    ..Block::default()
                });
            }
        }
        self.detail = Some(Detail {
            title: row.label,
            blocks,
        });
        Ok(())
    }

    async fn event(&mut self, db: &mut Db, scope: &Scope, value: &Value) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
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
            "view" => {
                let id = get("key").ok_or(Error::Invalid)?.to_owned();
                self.detail = None;
                self.inspect(db, scope, &id).await?;
            }
            "close_view" => self.detail = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn render(&mut self) -> Result<String> {
        let status = self
            .state
            .filters
            .get("status")
            .map_or("all", String::as_str);
        let rows: Vec<Row> = self
            .rows
            .iter()
            .filter(|row| match status {
                "standard" => !row.fixed && !row.customised(),
                "customised" => row.customised(),
                _ => true,
            })
            .cloned()
            .collect();
        let page = self.state.paginate(&rows);
        let counts = page.counts;
        self.shown = page.entries.len();
        if self.rows_changed {
            self.columns.load(page.entries, |row| row.id.clone());
        }
        let header = render(Header {
            title: Html::text("Templates"),
            ..Header::default()
        })?;
        let mut line = Html::text("Change a template with your AI bot. Set it up in ");
        line.push(&render(ActionLink {
            href: "/settings/ai-connections",
            body: Html::text("My settings › AI Connect"),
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
            vec![ToolbarControl::select(
                "templates-status",
                "status",
                "Status",
                &form["status"],
                vec![
                    Choice::new("All", "all"),
                    Choice::new("Standard", "standard"),
                    Choice::new("Customised", "customised"),
                ],
            )],
        ))?;
        let mut table_rows = Vec::with_capacity(page.entries.len());
        for row in page.entries {
            let mut table_row = FlexRow::new(row.id.clone())
                .slot("label", Html::text(&row.label))
                .slot("kind", Html::text(row.kind.noun()))
                .slot("used_for", Html::text(&row.used_for))
                .slot("status", Html::text(&row.status()));
            table_row.actions = render(IconButton {
                event: "view",
                name: "key",
                value: &row.id,
                ..IconButton::new("eye", row.kind.view())
            })?;
            table_rows.push(table_row);
        }
        let mut table = FlexTable::new("templates-table", self.columns.flex_columns(), table_rows)
            .pagination(Pagination::new("templates-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.caption = "Templates";
        table.framed = false;
        table.actions = true;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No template has this status.",
            )));
        }
        let card = render(Card {
            id: "templates-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let dialog = match &self.detail {
            Some(detail) => {
                let mut body = Html::EMPTY;
                for (index, block) in detail.blocks.iter().enumerate() {
                    let id = format!("templates-view-{index}");
                    let text = |part: &str, title: &str, value: &str| -> Result<Html> {
                        render(InlineLongText {
                            field: InlineField::new(format!("{id}-{part}"), part, title, value)
                                .readonly(),
                            rows: 4,
                        })
                    };
                    body.push(&render(SectionHeading {
                        title: &block.label,
                        id: &format!("{id}-heading"),
                        description: block.note,
                        actions: match &block.sample_pdf {
                            Some(path) => render(Button {
                                id: &format!("{id}-pdf"),
                                href: path,
                                body: Html::text("Open sample PDF"),
                                ..Button::default()
                            })?,
                            None => Html::EMPTY,
                        },
                        ..SectionHeading::default()
                    })?);
                    let mut items = Vec::new();
                    if !block.wording.is_empty() {
                        items.push(Fact {
                            title: "Wording",
                            value: text("wording", "Wording", &block.wording)?,
                            ..Fact::default()
                        });
                    }
                    // A preview that reads the same as the wording says nothing more.
                    if let Some(preview) = block.preview.as_ref().filter(|p| **p != block.wording) {
                        items.push(Fact {
                            title: "Preview with sample facts",
                            value: text("preview", "Preview with sample facts", preview)?,
                            ..Fact::default()
                        });
                    }
                    if !items.is_empty() {
                        body.push(&render(Facts {
                            id: &format!("{id}-facts"),
                            items,
                        })?);
                    }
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
        View {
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
            self.load(request.db, request.scope).await?;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Event(value) => self.event(request.db, request.scope, value).await?,
            }
            let html = self.render()?;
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
            let mut index = Index::new(self.clone(), request.query)?;
            index.load(request.db, scope).await?;
            let html = index.render()?;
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
