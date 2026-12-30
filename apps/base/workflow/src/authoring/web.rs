//! The definition pages (ADR 44): the list of processes this tenant can edit
//! and, in `editor`, the one step editor. Both read the Engine and write
//! through the same operations agents call.
use super::{editor::Editor, operations::COPY, store::DefinitionSummary, MANAGE, VIEW};
use crate::Engine;
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_grid::KeptColumns;
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Method, PageSection, PageWrites, Pending, Route, PAGE_SECTIONS,
        PAGE_WRITES, ROUTES,
    },
    Contribution, Provenance,
};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, BuiltinColumn, Card, ColumnsOutcome, FilterToolbar, FlexRow, FlexTable, Header, Html,
    IconButton, ListColumns, ListSpec, ListState, Pagination, RecordLink, StatusKind, TableEmpty,
    ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/workflow",
    static DEFINITIONS = bilibi_table_columns::TableColumns::new("base_workflow_definitions")
        .labels(&[("owner", "Run by"), ("subject_type", "Record kind")]);
}

pub const INDEX: &str = "/workflow/definitions";
pub(crate) const EDITOR: &str = "/workflow/definitions/{id}";
pub(crate) const PAGES: &str = "base/workflow.definition-pages";
const TITLE: &str = "Workflow";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

macro_rules! provenance {
    () => {
        Provenance {
            module: super::MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(ROUTES, "base/workflow.definitions", provenance!(), &Route {
    company_scope: CompanyScope::Tenant, method: Method::Get, path: INDEX, service: PAGES,
    operation: "index", access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "base/workflow.definition", provenance!(), &Route {
    company_scope: CompanyScope::Tenant, method: Method::Get, path: EDITOR, service: PAGES,
    operation: "editor", access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[
        ("copy", COPY),
        ("edit", super::operations::SAVE),
        ("save", super::operations::SAVE),
        ("publish_open", super::operations::SAVE),
        ("publish", super::operations::PUBLISH_DRAFT),
        ("discard", super::operations::DISCARD),
        ("restore", super::operations::RESTORE),
    ],
    pending: Pending::None,
}) }
inventory::submit! { Contribution::new(PAGE_SECTIONS, "base/workflow.definitions", provenance!(), &PageSection {
    route: "base/workflow.definitions", title: "Processes and their steps", anchor: "workflow-definitions-card",
    keywords: &["workflow", "process", "steps", "automation", "journey"], query: None,
}) }

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 50,
        page_size_param: "per_page".into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("workflow definition list spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub engine: Arc<Engine>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}

/// A write an operation refused, as a page shows it.
pub(crate) enum Refusal {
    /// Sentences by input path, such as `document.s2.label`.
    Invalid(BTreeMap<String, Vec<String>>),
    /// Someone else changed it first.
    Stale,
    /// 2FA is needed; the reason names what was wrong with the code.
    StepUp(&'static str),
    Message(std::borrow::Cow<'static, str>),
}

pub(crate) fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

impl Pages {
    pub(crate) async fn display(&self, db: &Db, scope: &Scope) -> Result<DisplayContext> {
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        self.display.display(&**client, scope, None, locale).await
    }

    pub(crate) async fn capabilities(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<std::collections::BTreeSet<&'static str>> {
        let client = db.get().await?;
        bilibi_authz::effective_capabilities(&**client, scope).await
    }

    /// One page write through the operation the event declares.
    pub(crate) async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        (event, contract): (&str, &'static str),
        input: Value,
    ) -> Result<std::result::Result<Value, Refusal>> {
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract,
        };
        let error = match self.contracts.submit(db, &call, input).await {
            Ok(mut reply) => return Ok(Ok(reply["result"].take())),
            Err(error) => error,
        };
        Ok(Err(match error {
            ContractError::InvalidInput(fields) => Refusal::Invalid(fields),
            ContractError::Backend(Error::Unauthorized) => return Err(Error::Unauthorized),
            ContractError::Backend(Error::Conflict | Error::Stale { .. }) => Refusal::Stale,
            ContractError::Backend(Error::StepUpRequired { reason, .. }) => Refusal::StepUp(reason),
            ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
                Refusal::Message(bilibi_ui::forbidden("change this process").into())
            }
            ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
                Refusal::Message("This no longer exists.".into())
            }
            _ => Refusal::Message("That did not work.".into()),
        }))
    }
}

/// The instant a definition query wrote, as the reader sees it.
pub(crate) fn when(display: &DisplayContext, at: &str) -> Option<bilibi_datetime::Rendered> {
    let at = at.parse::<jiff::Timestamp>().ok()?;
    Some(display.render(
        at,
        bilibi_datetime::Format::DateTime,
        bilibi_datetime::Precision::Minute,
    ))
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group() %}{% endcall %}{% call ui::page(id="workflow-definitions-page") %}{{ header }}{{ toolbar }}{{ card }}{% endcall %}</div>"#,
    ext = "html"
)]
struct View {
    header: Html,
    toolbar: Html,
    card: Html,
}

struct Index {
    pages: Pages,
    framed: bool,
    state: ListState,
    columns: KeptColumns,
    rows: Vec<DefinitionSummary>,
    may_copy: bool,
    rows_changed: bool,
    shown: usize,
    notice: Option<(StatusKind, String)>,
    redirect: Option<String>,
}

fn title(definition: &DefinitionSummary) -> &str {
    definition
        .described
        .as_ref()
        .map_or(definition.key.as_str(), |d| d.title.as_str())
}

fn row_key(definition: &DefinitionSummary) -> String {
    definition.id.map_or_else(
        || format!("default:{}", definition.key),
        |id| id.to_string(),
    )
}

impl Index {
    fn new(pages: Pages, framed: bool, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            framed,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            // columns: DEFINITIONS
            columns: KeptColumns::later(
                views.clone(),
                "base-workflow-definitions",
                ListColumns::mount(
                    "workflow-definitions",
                    vec![
                        BuiltinColumn::new("name", "Name"),
                        BuiltinColumn::new("key", "Key"),
                        BuiltinColumn::new("published", "Published"),
                        BuiltinColumn::new("draft", "Draft"),
                    ],
                )
                .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows: Vec::new(),
            may_copy: false,
            rows_changed: true,
            shown: 0,
            notice: None,
            redirect: None,
        })
    }

    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.may_copy = self.pages.capabilities(db, scope).await?.contains(MANAGE);
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        self.rows = self.pages.engine.definitions_in(&sql, scope).await?;
        sql.commit().await?;
        self.rows
            .sort_by_key(|row| (title(row).to_lowercase(), row.key.clone()));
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
            "copy" => {
                let key = get("key").ok_or(Error::Invalid)?.to_owned();
                let result = self
                    .pages
                    .submit(db, scope, credential, ("copy", COPY), json!({ "key": key }))
                    .await?;
                match result {
                    Ok(made) => {
                        let id = made["definition_id"].as_i64().ok_or(Error::Internal)?;
                        self.redirect = Some(format!("{INDEX}/{id}"));
                    }
                    Err(Refusal::Stale) => {
                        self.notice = Some((
                            StatusKind::Info,
                            "Someone else already copied this default. Open it from the list."
                                .into(),
                        ));
                    }
                    Err(Refusal::Message(message)) => {
                        self.notice = Some((StatusKind::Error, message.into()));
                    }
                    Err(_) => {
                        self.notice = Some((
                            StatusKind::Error,
                            "This default could not be copied. Nothing was changed.".into(),
                        ));
                    }
                }
                self.load(db, scope).await?;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let display = self.pages.display(db, scope).await?;
        let rows: Vec<DefinitionSummary> = self
            .rows
            .iter()
            .filter(|row| bilibi_ui::matches_search(&self.state.search, &[title(row), &row.key]))
            .cloned()
            .collect();
        let page = self.state.paginate(&rows);
        let counts = page.counts;
        self.shown = page.entries.len();
        if self.rows_changed {
            self.columns.load(page.entries, row_key);
        }
        let header = render(Header {
            title: Html::text(TITLE),
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "workflow-definitions-filters",
            vec![ToolbarControl::search(
                "workflow-definitions-search",
                "search",
                "Search processes",
                &form["search"],
                "Search by name or key...",
            )],
        ))?;
        let mut table_rows = Vec::with_capacity(page.entries.len());
        for row in page.entries {
            let name = title(row);
            let cell = match row.id {
                Some(id) => render(RecordLink {
                    workspace: self.framed,
                    kind: "workflow_definition",
                    record_id: &id.to_string(),
                    href: &format!("{INDEX}/{id}"),
                    class: "",
                    body: Html::text(name),
                })?,
                None => Html::text(name),
            };
            let published = match (row.published_version, row.published_at.as_deref()) {
                (Some(version), at) => match at.and_then(|at| when(&display, at)) {
                    Some(at) => format!("Version {version}, {}", at.text),
                    None => format!("Version {version}"),
                },
                (None, _) if row.code_version.is_some() => "Built-in default".into(),
                (None, _) => "Not published".into(),
            };
            let mut table_row = FlexRow::new(row_key(row))
                .slot("name", cell)
                .slot("key", Html::text(&row.key))
                .slot("published", Html::text(&published))
                .slot(
                    "draft",
                    Html::text(if row.has_draft {
                        "Unpublished changes"
                    } else {
                        ""
                    }),
                );
            if row.id.is_none() && self.may_copy {
                table_row.actions = render(IconButton {
                    event: "copy",
                    data_role: "write",
                    name: "key",
                    value: &row.key,
                    ..IconButton::duplicate(&format!("Copy default of {name} to a draft"))
                })?;
            }
            table_rows.push(table_row);
        }
        // A built-in default nobody has copied has no record yet.
        let ids = page.entries.iter().filter_map(|row| row.id);
        DEFINITIONS.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new(
            "workflow-definitions-table",
            self.columns.flex_columns(),
            table_rows,
        )
        .pagination(Pagination::new(
            "workflow-definitions-pagination",
            counts,
            &PAGE_SIZES,
        ));
        self.columns.apply_to(&mut table);
        table.caption = "Processes";
        table.framed = false;
        table.actions = self.may_copy;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.state.search.trim().is_empty() {
                    "No installed module has a process you can edit yet."
                } else {
                    "No process matches your search."
                },
            )));
        }
        let card = render(Card {
            id: "workflow-definitions-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        View {
            header,
            toolbar,
            card,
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
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                rows: self.shown,
                notice: self.notice.take(),
                redirect: self.redirect.take(),
                ..LiveBody::default()
            })
        })
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        matches!(operation, "index" | "editor").then_some(TITLE)
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let (html, title) = match request.operation {
                "index" => {
                    let mut index = Index::new(self.clone(), request.framed, request.query)?;
                    index.load(request.db, scope).await?;
                    (index.render(request.db, scope).await?, None)
                }
                "editor" => {
                    let mut editor = Editor::new(self.clone(), request.path, request.query)?;
                    editor.load(request.db, scope).await?;
                    let html = editor.render(request.db, scope).await?;
                    (html, editor.title())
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
            Ok(match request.operation {
                "index" => Some(
                    Box::new(Index::new(self.clone(), request.framed, request.query)?)
                        as Box<dyn LiveState<Scope, Error>>,
                ),
                "editor" => Some(
                    Box::new(Editor::new(self.clone(), request.path, request.query)?)
                        as Box<dyn LiveState<Scope, Error>>,
                ),
                _ => None,
            })
        })
    }
}

bilibi_authz::page_history!(
    "base/workflow",
    PAGES,
    ["editor"],
    bilibi_authz::history::Shows::Record {
        kinds: &[super::AUDIT],
        id: "id",
        editors: bilibi_authz::history::Editors::AnyOf {
            keys: &[super::MANAGE],
            table: "base_workflow_definitions",
        },
    }
);
bilibi_authz::page_history!(
    "base/workflow",
    PAGES,
    ["index"],
    bilibi_authz::history::Shows::None("Each row opens a page with its own History.")
);
