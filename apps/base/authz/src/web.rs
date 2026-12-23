//! The `base/authz.pages` adapter: it dispatches each discovered route's
//! operation to its screen (capabilities in `capabilities_web.rs`, roles in
//! `roles_web.rs`, field restrictions in `restrictions_web.rs`) and owns the
//! decision-log screen itself.
//!
//! `/authz/decision-logs` (`base/authz.pages`, operation `decision-logs`):
//! authorization decisions, newest first.
//!
//! The screen people reach for when someone says "it says I can't": the
//! result filter narrows to denials and every row shows its reason. The route
//! guard checks `admin.authz.decision-log.list` on every request and live event.
//! The shared FlexTable provides the columns and customization. Actors show by
//! name through `base/principal_directory`; one it cannot name keeps "User 7".
//! Bilibi records every
//! decision against a tenant, so no row here is beyond the tenant's reach.
use crate::decision_logs::{self, DecisionLogSummary, Query, Sort};
use crate::restrictions_web;
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_locale::Locales;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices,
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, BadgeKind, BuiltinColumn, Card, ColumnType, ColumnsOutcome, FilterToolbar, FlexRow,
    FlexTable, Header, Html, ListColumns, ListSpec, ListState, PageCounts, Pagination, RecordState,
    RelatedRecord, SortDir, TableEmpty, ToolbarControl,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
    time::SystemTime,
};

pub(crate) fn columns() -> ListColumns {
    let builtins = vec![
        {
            let mut column = BuiltinColumn::new("occurred_at", "When").sortable("occurred_at");
            column.sort_id = Some("logs-sort-occurred_at".into());
            column.kind = ColumnType::Datetime;
            column
        },
        {
            let mut column = BuiltinColumn::new("actor_type", "Actor").sortable("actor_type");
            column.sort_id = Some("logs-sort-actor_type".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("capability", "Capability").sortable("capability");
            column.sort_id = Some("logs-sort-capability".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("allowed", "Result").sortable("allowed");
            column.sort_id = Some("logs-sort-allowed".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("reason", "Reason").sortable("reason");
            column.sort_id = Some("logs-sort-reason".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("resource", "Resource").sortable("resource");
            column.sort_id = Some("logs-sort-resource".into());
            column
        },
    ];
    // columns: DECISIONS
    ListColumns::mount("decision-logs", builtins).expect("decision-logs columns")
}

bilibi_table_columns::table_columns! { "base/authz",
    static DECISIONS = bilibi_table_columns::TableColumns::new("authz_decision_log")
        .labels(&[("acting_for_user_id", "Acting for"), ("via", "Given through")])
        .references(&[("user_id", "users"), ("acting_for_user_id", "users")])
        .shown(&[
            ("created_at", "occurred_at"),
            ("principal_type", "actor_type"),
            ("user_id", "actor_type"),
            ("resource_type", "resource"),
            ("resource_id", "resource"),
        ]);
    pub(crate) static ROLES = bilibi_table_columns::TableColumns::new("roles")
        .labels(&[("requires_engagement", "For an engagement")]);
    // A holder through a mapped group has no assignment of their own.
    pub(crate) static HOLDERS = bilibi_table_columns::TableColumns::new("principal_roles")
        .key(&["role_id", "user_id"])
        .shown(&[("user_id", "principal_id")]);
    pub(crate) static RESTRICTIONS = bilibi_table_columns::TableColumns::new("field_restrictions")
        .key(&["table_id", "field_id"])
        .shown(&[
            ("table_id", "table"),
            ("field_id", "field"),
            ("role_id", "restricted_for"),
            ("created_at", "since"),
        ]);
}

const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];

/// `occurred_at` opens descending, every other column
/// ascending; the page-size key is `per_page`; `result` is ``/allowed/denied.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("occurred_at".into(), SortDir::Desc),
            ("actor_type".into(), SortDir::Asc),
            ("capability".into(), SortDir::Asc),
            ("allowed".into(), SortDir::Asc),
            ("reason".into(), SortDir::Asc),
            ("resource".into(), SortDir::Asc),
        ]),
        default_sort: Some("occurred_at".into()),
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([(
            "result".into(),
            bilibi_ui::Filter::one_of(&["", "allowed", "denied"], ""),
        )]),
        ..ListSpec::default()
    }
    .shared()
    .expect("decision log list spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub struct Pages {
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub grants: Arc<crate::grants::Grants>,
    pub restrictions: Arc<crate::restrictions::FieldRestrictions>,
    /// Names and proves the companies custom roles belong to.
    pub parties: Arc<bilibi_tenancy::PartyProofs>,
    pub step_up: Arc<bilibi_step_up::StepUp>,
    pub writer: Arc<crate::PageWriterBinding>,
    /// Names the people behind decision-log rows and role principals.
    pub directory: Arc<PrincipalDirectory>,
}
impl Pages {
    async fn view(
        &self,
        db: &mut Db,
        scope: &Scope,
        state: &mut ListState,
        columns: &mut ListColumns,
    ) -> Result<String> {
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        let display = self.display.display(&**client, scope, None, locale).await?;
        let reach = match scope.principal() {
            Some(_) => None,
            None => Some(
                self.parties
                    .reachable_organisations(&**client, scope)
                    .await?
                    .into_iter()
                    .map(|company| company.id.get())
                    .collect::<Vec<_>>(),
            ),
        };
        let reach = reach.as_deref();
        let mut page = decision_logs::list(&**client, scope, &query(state), reach).await?;
        // An out-of-range page (a stale link, a shrunk filter) lands on the last
        // real page instead of an empty one with no pager.
        let pages = page.total_entries.div_ceil(state.page_size);
        if state.clamp_to_last_page(pages, true) {
            page = decision_logs::list(&**client, scope, &query(state), reach).await?;
        }
        let known = names(&self.directory, &**client, scope, &actors(&page.entries)).await;
        let ids = page.entries.iter().map(|log| log.id);
        DECISIONS.load(db, scope, columns, ids).await?;
        render_page(
            state,
            columns,
            &display,
            &known,
            &page.entries,
            page.total_entries,
        )
    }
}

/// The principal a row's actor id means; a system principal has none.
fn principal(actor_type: &str, id: i64) -> Option<PrincipalRef> {
    let kind = match actor_type {
        "user" => PrincipalKind::User,
        "agent" => PrincipalKind::Agent,
        _ => return None,
    };
    PrincipalRef::new(kind, id).ok()
}

/// What the directory knows about the principals on one page.
#[derive(Default)]
pub(crate) struct Known {
    names: HashMap<PrincipalRef, String>,
    /// The page of each principal this reader may open.
    pages: HashMap<PrincipalRef, String>,
}

/// The decision-log actors (and the users they acted for) on one page.
fn actors(entries: &[DecisionLogSummary]) -> Vec<PrincipalRef> {
    entries
        .iter()
        .flat_map(|log| {
            [
                principal(&log.actor_type, log.actor_id),
                log.acting_for_user_id.and_then(|id| principal("user", id)),
            ]
        })
        .flatten()
        .collect()
}

/// Names and pages for the principals on one page, read once. A directory
/// failure leaves every principal with its durable label and no link rather
/// than failing the page.
pub(crate) async fn names<
    C: bilibi_principal_directory::DirectoryClient + bilibi_tenancy::ReadClient,
>(
    directory: &PrincipalDirectory,
    client: &C,
    scope: &Scope,
    candidates: &[PrincipalRef],
) -> Known {
    if candidates.is_empty() {
        return Known::default();
    }
    let names = directory
        .rank(
            client,
            scope,
            candidates,
            &bilibi_principal_directory::Query::default(),
        )
        .await
        .map(|ranked| {
            ranked
                .named
                .into_iter()
                .map(|named| (named.principal, named.name))
                .collect()
        })
        .unwrap_or_default();
    let pages = directory
        .pages(client, scope, candidates)
        .await
        .unwrap_or_default();
    Known { names, pages }
}

/// A principal's name, linked when the reader may open its page, or its
/// durable label ("User 7") without a link when none is known.
pub(crate) fn person(known: &Known, id: String, principal: PrincipalRef) -> Result<Html> {
    let Some(name) = known.names.get(&principal) else {
        return Ok(Html::text(&principal.durable_label()));
    };
    match known.pages.get(&principal) {
        Some(href) => render(RelatedRecord::new(
            id,
            principal.kind().key(),
            principal.id().to_string(),
            RecordState::Named {
                label: name.clone(),
                href: Some(href.clone()),
            },
        )),
        None => Ok(Html::text(name)),
    }
}

fn query(state: &ListState) -> Query {
    Query {
        search: state.search.clone(),
        allowed: match state.filters["result"].as_str() {
            "allowed" => Some(true),
            "denied" => Some(false),
            _ => None,
        },
        sort: state
            .sort_by
            .as_deref()
            .and_then(Sort::parse)
            .unwrap_or(Sort::OccurredAt),
        descending: state.sort_dir == Some(SortDir::Desc),
        page: state.page,
        page_size: state.page_size,
    }
}

fn parse(values: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)
}

pub(crate) fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

/// One instant, the datetime contract: both server-decidable
/// texts travel with the element so the shell's display-mode control can swap
/// them without a re-render.
#[derive(Template)]
#[template(
    source = r#"<span class="whitespace-nowrap tabular-nums text-ink-muted"><time id="{{ id }}" datetime="{{ iso }}" data-format="datetime" data-precision="minute" data-mode="{{ mode }}" data-text-company="{{ company }}" data-text-utc="{{ utc }}" data-follow-shell="true" data-hook="DateTime" class="tabular-nums">{{ text }}</time></span>"#,
    ext = "html"
)]
pub(crate) struct WhenCell {
    pub(crate) id: String,
    pub(crate) iso: String,
    pub(crate) text: String,
    pub(crate) company: String,
    pub(crate) utc: String,
    pub(crate) mode: &'static str,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}<span class="whitespace-nowrap text-ink">{% if let Some(badge) = badge %}{% call ui::badge() %}{{ badge }}{% endcall %}<span class="ml-1">{{ name }}</span>{% else %}{{ name }}{% endif %}{% if let Some(user) = acting_for %}<span class="ml-1 text-xs text-ink-muted">(as {{ user }})</span>{% endif %}</span>"#,
    ext = "html"
)]
struct ActorCell<'a> {
    /// The kind badge, left out for a user: the name says who acted.
    badge: Option<&'a str>,
    name: Html,
    acting_for: Option<Html>,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::badge(kind=kind) %}{{ label }}{% endcall %}"#,
    ext = "html"
)]
struct ResultCell {
    kind: BadgeKind,
    label: &'static str,
}

#[derive(Template)]
#[template(
    source = r#"<span class="{{ class }}">{{ text }}</span>"#,
    ext = "html"
)]
pub(crate) struct TextCell<'a> {
    pub(crate) class: &'a str,
    pub(crate) text: &'a str,
}

fn actor_cell<'a>(known: &Known, log: &'a DecisionLogSummary) -> Result<ActorCell<'a>> {
    let acting_for = log
        .acting_for_user_id
        .and_then(|id| principal("user", id))
        .map(|user| person(known, format!("logs-{}-for", log.id), user))
        .transpose()?;
    Ok(
        match (
            log.actor_type.as_str(),
            principal(&log.actor_type, log.actor_id),
        ) {
            ("user", Some(user)) => ActorCell {
                badge: None,
                name: person(known, format!("logs-{}-actor", log.id), user)?,
                acting_for,
            },
            ("agent", Some(agent)) => ActorCell {
                badge: Some("Employee"),
                name: person(known, format!("logs-{}-actor", log.id), agent)?,
                acting_for,
            },
            ("system", _) => ActorCell {
                badge: Some("System"),
                name: Html::text(log.system_principal.as_deref().unwrap_or_default()),
                acting_for,
            },
            (other, _) => ActorCell {
                badge: Some(other),
                name: Html::text(&log.actor_id.to_string()),
                acting_for,
            },
        },
    )
}

fn resource_label(log: &DecisionLogSummary) -> String {
    match (&log.resource_type, &log.resource_id) {
        (None, _) => "—".into(),
        (Some(kind), None) => kind.clone(),
        (Some(kind), Some(id)) => format!("{kind} #{id}"),
    }
}

fn when(display: &DisplayContext, id: i64, at: SystemTime) -> Result<Html> {
    let instant = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    let rendered = display.render(instant, Format::DateTime, Precision::Minute);
    render(WhenCell {
        id: format!("log-occurred-{id}"),
        iso: rendered.iso,
        text: rendered.text,
        company: rendered.company,
        utc: rendered.utc,
        mode: rendered.mode.as_str(),
    })
}

fn row(display: &DisplayContext, known: &Known, log: &DecisionLogSummary) -> Result<FlexRow> {
    let mut row = FlexRow::new(log.id.to_string());
    row.dom_id = Some(format!("logs-{}", log.id));
    let cells = vec![
        when(display, log.id, log.occurred_at)?,
        render(actor_cell(known, log)?)?,
        render(TextCell {
            class: "font-mono text-xs text-ink",
            text: &log.capability,
        })?,
        render(if log.allowed {
            ResultCell {
                kind: BadgeKind::Success,
                label: "Allowed",
            }
        } else {
            ResultCell {
                kind: BadgeKind::Danger,
                label: "Denied",
            }
        })?,
        render(TextCell {
            class: "text-ink-muted",
            text: &decision_logs::reason_text(&log.reason, log.via.as_deref()),
        })?,
        render(TextCell {
            class: "text-ink-muted",
            text: &resource_label(log),
        })?,
    ];
    for (id, cell) in [
        "occurred_at",
        "actor_type",
        "capability",
        "allowed",
        "reason",
        "resource",
    ]
    .into_iter()
    .zip(cells)
    {
        row = row.slot(id, cell);
    }
    Ok(row)
}

fn render_page(
    state: &ListState,
    columns: &ListColumns,
    display: &DisplayContext,
    known: &Known,
    entries: &[DecisionLogSummary],
    total: u64,
) -> Result<String> {
    let mut html = render(Header {
        title: Html::text("Decision Logs"),
        subtitle: DECISION_LOGS_DESCRIPTION,
        ..Header::default()
    })?;
    let form = state.filters_form();
    html.push(&render(FilterToolbar::new(
        "logs-filters",
        vec![
            ToolbarControl::search(
                "logs-search",
                "search",
                "Search decisions",
                &form["search"],
                "Search capability, reason or resource",
            ),
            ToolbarControl::select(
                "logs-result",
                "result",
                "Filter by result",
                &form["result"],
                choices(&[
                    ("All results", ""),
                    ("Allowed", "allowed"),
                    ("Denied", "denied"),
                ]),
            ),
        ],
    ))?);
    let counts = PageCounts::new(state.page, state.page_size, total);
    let mut table = FlexTable::new(
        "decision-logs",
        columns.flex_columns(),
        entries
            .iter()
            .map(|log| row(display, known, log))
            .collect::<Result<Vec<_>>>()?,
    )
    .sorted(state.sort_by.as_deref(), state.sort_dir)
    .pagination(Pagination::new("logs-pagination", counts, &PAGE_SIZES));
    columns.apply_to(&mut table);
    table.caption = "Authorization decisions";
    table.framed = false;
    if total == 0 {
        table.empty = Some(TableEmpty::Content(Html::text(
            if state.search.is_empty() && state.filters["result"].is_empty() {
                "No decisions recorded yet."
            } else {
                "No decisions match these filters."
            },
        )));
    }
    html.push(&render(Card {
        id: "decision-logs-card",
        inner_class: "p-0",
        body: render(table)?,
        ..Card::default()
    })?);
    Ok(render(bilibi_ui::Page {
        id: "decision-logs-index",
        body: html,
        ..bilibi_ui::Page::default()
    })?
    .as_str()
    .to_owned())
}

struct DecisionLogs {
    pages: Pages,
    state: ListState,
    columns: ListColumns,
}

/// The role id of `/authz/roles/{id}`; anything else is the same not-found
/// answer as a role another tenant owns.
fn role_id(path: &std::collections::HashMap<String, String>) -> Result<i64> {
    params::positive_id(path.get("id").map(String::as_str)).ok_or(Error::NotFound)
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DECISION_LOGS_DESCRIPTION: &str = "See who was allowed or refused access, newest first.";
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "decision-logs" => DECISION_LOGS_DESCRIPTION,
            "roles" => crate::roles_web::DESCRIPTION,
            "role-create" => crate::roles_web::CREATE_DESCRIPTION,
            restrictions_web::OPERATION => restrictions_web::DESCRIPTION,
            crate::step_up_web::OPERATION => crate::step_up_web::DESCRIPTION,
            _ => return None,
        })
    }
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "roles" => &["permissions", "access control"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(match operation {
            "decision-logs" => "Decision Logs",
            "capabilities" => "Capabilities",
            "roles" => "Roles",
            "role-create" => "Create Role",
            restrictions_web::OPERATION => "Field Restrictions",
            crate::step_up_web::OPERATION => "Step-up 2FA",
            // A role page is titled by the role's name (PageBody.title).
            _ => return None,
        })
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut title = None;
            let html = match request.operation {
                "decision-logs" => {
                    self.view(db, scope, &mut parse(request.query)?, &mut columns())
                        .await?
                }
                "capabilities" => crate::capabilities_web::view(
                    &mut crate::capabilities_web::parse(request.query)?,
                    &crate::capabilities_web::columns(),
                )?,
                "roles" => {
                    self.roles_view(
                        db,
                        scope,
                        &mut crate::roles_web::parse(request.query)?,
                        &mut crate::roles_web::columns(),
                    )
                    .await?
                }
                "role-create" => {
                    crate::roles_web::create_view(db, self, scope, request.query).await?
                }
                "role" => {
                    let (html, name) = crate::role_page::RoleShow::new(
                        self.clone(),
                        role_id(request.path)?,
                        crate::roles_web::principal_columns(),
                    )
                    .view(db, scope)
                    .await?;
                    title = Some(name);
                    html
                }
                restrictions_web::OPERATION => {
                    restrictions_web::Screen::mount(db, self, scope)
                        .await?
                        .body(db, scope)
                        .await?
                }
                crate::step_up_web::OPERATION => {
                    self.step_up_view(db, scope, request.query).await?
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
        let db = request.db;
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = match request.operation {
                "decision-logs" => Box::new(DecisionLogs {
                    pages: self.clone(),
                    state: parse(request.query)?,
                    columns: columns(),
                }),
                "capabilities" => Box::new(crate::capabilities_web::Capabilities {
                    state: crate::capabilities_web::parse(request.query)?,
                    columns: crate::capabilities_web::columns(),
                }),
                "roles" => Box::new(crate::roles_web::Roles {
                    pages: self.clone(),
                    state: crate::roles_web::parse(request.query)?,
                    columns: crate::roles_web::columns(),
                }),
                "role-create" => {
                    let scope = request.scope.ok_or(Error::Unauthorized)?;
                    Box::new(
                        crate::roles_web::RoleCreate::mount(db, self.clone(), scope, request.query)
                            .await?,
                    )
                }
                "role" => Box::new(crate::role_page::RoleShow::new(
                    self.clone(),
                    role_id(request.path)?,
                    crate::roles_web::principal_columns(),
                )),
                restrictions_web::OPERATION => {
                    let scope = request.scope.ok_or(Error::Unauthorized)?;
                    Box::new(restrictions_web::Screen::mount(db, self, scope).await?)
                }
                crate::step_up_web::OPERATION => Box::new(crate::step_up_web::StepUpPolicy::mount(
                    self,
                    request.query,
                )?),
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for DecisionLogs {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.state = parse(values)?,
                LiveInput::Event(value) => {
                    let get = |key: &str| value.get(key).and_then(|v| v.as_str());
                    match get("type") {
                        Some("filters") => self.state.apply_filters(
                            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ),
                        Some("sort") => {
                            if !self.state.next_sort(get("sort").unwrap_or_default()) {
                                return Err(Error::Invalid);
                            }
                        }
                        Some("grid") => {
                            let values = value
                                .as_object()
                                .into_iter()
                                .flatten()
                                .filter_map(|(key, value)| {
                                    Some((key.clone(), value.as_str()?.to_owned()))
                                })
                                .collect();
                            if let ColumnsOutcome::Sort(key) = self.columns.handle(&values) {
                                if !self.state.next_sort(&key) {
                                    return Err(Error::Invalid);
                                }
                            }
                        }
                        Some("page") => self.state.put_page(get("page")),
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self
                .pages
                .view(db, request.scope, &mut self.state, &mut self.columns)
                .await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                ..LiveBody::default()
            })
        })
    }
}
