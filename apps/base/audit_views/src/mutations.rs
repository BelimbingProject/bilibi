//! `/audit/mutations` (`base/audit_views.pages`, operation `mutations`): the
//! tenant's data changes, newest first.
//!
//! The route guard checks `admin.audit.log.list` on every request and live
//! event. The values of a field the record's owner withholds from this reader
//! leave the entry before it is drawn (`bilibi_authz::fields::withheld_by_record_type`
//! over the field catalog's record types), so the list never shows a value the
//! record's own page would not.
//!
//! Beside the search, exact filters pick one record (`record_kind` and
//! `record_id`, matched whole against the recorded kind and ID) and one actor
//! (`actor_type` and `actor_id`), so record 4's trail never shows record 14 or
//! job 4 (`exact`).
//!
//! The list reads one period at a time (`period::ListPeriod`, the last 30 days
//! by default), counts its matches only up to `bilibi_audit::MAX_COUNT` and
//! orders by time alone, because the ledger can be large.
//!
//! The table streams up to 300 rows. Rendering every old and new value inline
//! made each row about 15 KB in the source, so a row's details cell paints the
//! field summary and builds the diff only while the row is open; the values
//! stay on the server either way. The toggle is a disclosure button, not a
//! data-changing button: `aria-expanded` follows the open state, a second
//! activation closes it, and click-away is not a close, so a reader selecting
//! text in the diff keeps it.
use crate::{
    diff,
    exact::{self, ACTOR_ID, ACTOR_TYPE, RECORD_ID, RECORD_KIND},
    period::{Changed, ListPeriod},
    present, subjects,
};
use askama::Template;
use bilibi_audit::{
    MutationEntry, MutationPage, MutationQuery, MutationSearchMatches, ACTOR_TYPES, MAX_PAGE_SIZE,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_locale::Locales;
use bilibi_tenancy::{ClientIdentity, Scope, SelfReport};
use bilibi_ui::{
    choices,
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, BadgeKind, BuiltinColumn, ColumnType, ColumnsOutcome, Filter, FilterToolbar, FlexRow,
    FlexTable, Html, ListColumns, ListSpec, ListState, PageCounts, Pagination, Restricted, SortDir,
    TableEmpty, ToolbarControl,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::SystemTime,
};

bilibi_table_columns::table_columns! { "base/audit_views",
    static MUTATIONS = bilibi_table_columns::TableColumns::new("base_audit_mutations")
        .labels(&[
            ("actor_tenant_id", "Actor's tenant"),
            ("agent_connection_id", "AI connection"),
            ("agent_permission", "AI permission level"),
            ("impersonator_id", "Signed in as them"),
            ("ip_address", "IP address"),
            ("is_retained", "Kept from removal"),
            ("recorded_at", "Recorded"),
            ("url", "Page address"),
            ("user_agent", "Browser"),
        ])
        .references(&[
            ("actor_tenant_id", "tenants"),
            ("agent_connection_id", "core_agent_connections"),
            ("impersonator_id", "users"),
        ])
        .shown(&[
            ("actor_id", "actor_type"),
            ("auditable_id", "auditable_type"),
            // The subject cell withholds these where the reader may not see them.
            ("subject_identifier", "auditable_type"),
            ("subject_id", "auditable_type"),
            ("subject_name", "auditable_type"),
            ("old_values", "details"),
            ("new_values", "details"),
        ])
        .exclude(&[
            ("chain_seq", "The tamper-evidence chain's own order"),
            ("partition_month", "Storage detail: the month partition"),
        ]);
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Review recorded data changes in a period, newest first.";
const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];

/// `occurred_at` is the only order (newest first, or oldest first); the
/// page-size key is `page_size`.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([("occurred_at".into(), SortDir::Desc)]),
        default_sort: Some("occurred_at".into()),
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: "page_size".into(),
        filters: BTreeMap::from([
            (
                "event".into(),
                Filter::one_of(&["", "created", "updated", "deleted"], ""),
            ),
            (RECORD_KIND.into(), Filter::string("")),
            (RECORD_ID.into(), Filter::string("")),
            (ACTOR_TYPE.into(), {
                let mut any = vec![""];
                any.extend_from_slice(&ACTOR_TYPES);
                Filter::one_of(&any, "")
            }),
            (ACTOR_ID.into(), Filter::string("")),
        ]),
        ..ListSpec::default()
    }
    .shared()
    .expect("audit mutations list spec")
});

fn builtins() -> Vec<BuiltinColumn> {
    let sortable = |mut column: BuiltinColumn, key: &str| {
        column = column.sortable(key);
        column.sort_id = Some(format!("mutations-sort-{key}"));
        column
    };
    let mut occurred = sortable(BuiltinColumn::new("occurred_at", "Occurred"), "occurred_at");
    occurred.kind = ColumnType::Datetime;
    vec![
        occurred,
        BuiltinColumn::new("actor_type", "Actor"),
        BuiltinColumn::new("event", "Event"),
        BuiltinColumn::new("auditable_type", "Subject"),
        BuiltinColumn::new("details", "Details"),
        BuiltinColumn::new("trace_id", "Trace"),
        BuiltinColumn::new("agent_self_report", SelfReport::LABEL),
        BuiltinColumn::new("client_identity", ClientIdentity::LABEL),
    ]
}

#[derive(Clone)]
pub(crate) struct Pages {
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    pub records: Arc<bilibi_records::Records>,
    pub settings: Arc<bilibi_settings::Settings>,
}
impl Pages {
    /// The reader's clock and date format.
    async fn display(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<DisplayContext> {
        let locale = self.locales.resolve(client, scope, None).await?.locale;
        self.display.display(client, scope, None, locale).await
    }
}

/// What the last read returned, kept so a column-arrangement press or a
/// details toggle redraws without another query. The entries are as stored:
/// the reader's withheld fields are read again on every redraw, so a field
/// restricted after the read is withheld from the next diff that opens.
struct Shown {
    page: MutationPage,
    display: DisplayContext,
    /// Why the chosen range lists nothing, when it cannot be resolved.
    range_error: Option<&'static str>,
    /// Why an exact filter lists nothing: an ID without its kind or type.
    filter_error: Option<&'static str>,
}

/// The exact filters as the read takes them.
struct Exact {
    record: (String, String),
    actor_id: Option<i64>,
}

pub(crate) struct Mutations {
    pages: Pages,
    list: ListState,
    period: ListPeriod,
    columns: ListColumns,
    /// The rows whose diff is open.
    open: HashSet<i64>,
    shown: Option<Shown>,
}

fn parse(values: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)
}
fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

impl Mutations {
    pub(crate) fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            pages,
            list: parse(query)?,
            period: ListPeriod::new("mutations-period", query),
            // columns: MUTATIONS
            columns: ListColumns::mount("mutations-table", builtins())
                .map_err(|_| Error::Internal)?,
            open: HashSet::new(),
            shown: None,
        })
    }

    /// The exact filters, or why they cannot be read.
    fn exact(&self) -> std::result::Result<Exact, &'static str> {
        let filter = |key: &str| self.list.filters[key].as_str();
        Ok(Exact {
            record: exact::record(filter(RECORD_KIND), filter(RECORD_ID))?,
            actor_id: exact::actor_id(filter(ACTOR_TYPE), filter(ACTOR_ID))?,
        })
    }

    fn query(
        &self,
        since: SystemTime,
        until: SystemTime,
        exact: &Exact,
        search_matches: MutationSearchMatches,
    ) -> MutationQuery {
        MutationQuery {
            search: self.list.search.clone(),
            event: self.list.filters["event"].clone(),
            auditable_type: exact.record.0.clone(),
            auditable_id: exact.record.1.clone(),
            actor_type: self.list.filters[ACTOR_TYPE].clone(),
            actor_id: exact.actor_id,
            since,
            until,
            descending: self.list.sort_dir != Some(SortDir::Asc),
            page: self.list.page,
            page_size: self.list.page_size.min(MAX_PAGE_SIZE),
            search_matches,
        }
    }

    /// Reads the page and the reader's clock. An out-of-range page lands on
    /// the last real page instead of an empty one with no pager.
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let display = {
            let client = db.get().await?;
            self.pages.display(&**client, scope).await?
        };
        let (since, until, range_error) = self.period.resolve(&display);
        let (page, filter_error) = match self.exact() {
            Ok(exact) => {
                let search_matches = if self.list.search.trim().is_empty() {
                    MutationSearchMatches::default()
                } else {
                    subjects::resolve_search(
                        db,
                        scope,
                        &self.pages.directory,
                        &self.pages.records,
                        &self.pages.settings,
                        since,
                        until,
                        &self.list.search,
                    )
                    .await?
                };
                let client = db.get_mut().await?;
                let mut page = bilibi_audit::list_mutations(
                    &mut *client,
                    scope,
                    &self.query(since, until, &exact, search_matches.clone()),
                )
                .await?;
                // A read that timed out has no total to clamp against.
                if !page.timed_out
                    && self
                        .list
                        .clamp_to_last_page(page.total_entries.div_ceil(self.list.page_size), true)
                {
                    page = bilibi_audit::list_mutations(
                        &mut *client,
                        scope,
                        &self.query(since, until, &exact, search_matches),
                    )
                    .await?;
                }
                (page, None)
            }
            Err(message) => (
                MutationPage {
                    entries: Vec::new(),
                    total_entries: 0,
                    more: false,
                    timed_out: false,
                },
                Some(message),
            ),
        };
        let ids: HashSet<i64> = page.entries.iter().map(|entry| entry.id).collect();
        self.open.retain(|id| ids.contains(id));
        self.shown = Some(Shown {
            page,
            display,
            range_error,
            filter_error,
        });
        Ok(())
    }

    pub(crate) async fn view(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        requery: bool,
    ) -> Result<String> {
        if requery || self.shown.is_none() {
            self.load(db, scope).await?;
        }
        let shown = self.shown.as_ref().ok_or(Error::Internal)?;
        let mut entries = shown.page.entries.clone();
        {
            let client = db.get().await?;
            crate::withhold::withhold(&**client, scope, &mut entries).await?;
        }
        let form = self.list.filters_form();
        let mut toolbar = FilterToolbar::new(
            "mutations-filters",
            vec![
                ToolbarControl::search(
                    "mutations-search",
                    "search",
                    "Search mutations",
                    &form["search"],
                    "Search actor, model, subject, event, or trace...",
                ),
                ToolbarControl::select(
                    "mutations-event",
                    "event",
                    "Filter by event",
                    &form["event"],
                    choices(&[
                        ("All Events", ""),
                        ("Created", "created"),
                        ("Updated", "updated"),
                        ("Deleted", "deleted"),
                    ]),
                ),
                ToolbarControl::text(
                    "mutations-record-kind",
                    RECORD_KIND,
                    "Record kind",
                    &form[RECORD_KIND],
                )
                .hint("The whole kind as recorded, such as core.document.document."),
                ToolbarControl::text(
                    "mutations-record-id",
                    RECORD_ID,
                    "Record ID",
                    &form[RECORD_ID],
                )
                .numeric()
                .hint("With a record kind: the number after # under the subject."),
                ToolbarControl::select(
                    "mutations-actor-type",
                    ACTOR_TYPE,
                    "Filter by actor type",
                    &form[ACTOR_TYPE],
                    exact::actor_types(&[]),
                ),
                exact::actor_id_control("mutations", &form[ACTOR_ID]),
            ],
        );
        toolbar.class = "mb-0 min-w-0 flex-1";
        let toolbar = render(toolbar)?;
        let refs: Vec<bilibi_records::Reference> = entries
            .iter()
            .map(|mutation| {
                bilibi_records::Reference::new(&mutation.auditable_type, &mutation.auditable_id)
            })
            .collect();
        let resolved = self
            .pages
            .records
            .resolve(db, scope, &refs)
            .await
            .unwrap_or_default();
        let mut subjects =
            std::collections::HashMap::<(&str, &str), bilibi_records::Resolved>::new();
        for (reference, row) in refs.iter().zip(resolved) {
            subjects.insert((reference.kind.as_str(), reference.id.as_str()), row);
        }
        let extra_users = subjects::referenced_user_ids(&entries);
        let role_ids = subjects::referenced_role_ids(&entries);
        let (names, roles) = {
            let client = db.get().await?;
            let names = crate::names::Names::read_with_users(
                &self.pages.directory,
                &**client,
                scope,
                entries.iter().map(|m| {
                    (
                        m.actor_type.as_str(),
                        m.actor_id,
                        m.impersonator_id,
                        m.agent_connection_id,
                    )
                }),
                extra_users,
            )
            .await;
            let roles = bilibi_authz::roles::names_by_ids(&**client, scope, &role_ids)
                .await
                .unwrap_or_default();
            (names, roles)
        };
        let companies = subjects::company_names(&self.pages.records, db, scope, &entries).await;
        let subject_ctx = subjects::SubjectContext {
            roles,
            companies,
            settings: self.pages.settings.clone(),
        };
        let references = diff::References::read(
            &self.pages.records,
            self.pages.settings.clone(),
            &names,
            db,
            scope,
            entries
                .iter()
                .filter(|mutation| self.open.contains(&mutation.id)),
        )
        .await;
        let mut rows = Vec::new();
        for mutation in &entries {
            let resolved = subjects.get(&(
                mutation.auditable_type.as_str(),
                mutation.auditable_id.as_str(),
            ));
            rows.push(row(
                &shown.display,
                self.open.contains(&mutation.id),
                mutation,
                &names,
                &subject_ctx,
                (&self.pages.records, &references),
                resolved,
            )?);
        }
        let counts = PageCounts::new(
            self.list.page,
            self.list.page_size,
            shown.page.total_entries,
        );
        let ids = entries.iter().map(|mutation| mutation.id);
        MUTATIONS.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new("mutations-table", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            // A phone card names what changed, how, when and what the change
            // was: the details toggle is what this page is for.
            .phone_columns(&["auditable_type", "event", "occurred_at", "details"])
            .pagination(Pagination::new("mutations-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.framed = false;
        table.caption = "Data mutations";
        if shown.page.total_entries == 0 {
            let narrowed = self.list.has_filters();
            table.empty = Some(TableEmpty::Content(Html::text(if shown.page.timed_out {
                "Nothing to show: the search was stopped before it finished."
            } else if narrowed {
                "No data changes in this period match the filters."
            } else {
                "No data changes in this period. Choose a longer period to see earlier ones."
            })));
        }
        MutationsView {
            toolbar,
            period: render(self.period.filter.clone())?,
            range_error: shown.range_error,
            filter_error: shown.filter_error,
            timed_out: shown.page.timed_out,
            more: shown.page.more,
            table: render(table)?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

#[derive(Template)]
#[template(path = "mutations.html")]
struct MutationsView {
    toolbar: Html,
    period: Html,
    range_error: Option<&'static str>,
    filter_error: Option<&'static str>,
    timed_out: bool,
    more: bool,
    table: Html,
}

/// One rendered field of an open diff: `label` is what the reader calls it.
pub(crate) struct DiffLine {
    pub field: String,
    pub label: String,
    pub sensitive: bool,
    pub masked: bool,
    pub capture_redacted: bool,
    pub withheld: bool,
    pub restricted: Html,
    pub old: Html,
    pub new: Html,
}

/// The diff rows of one entry with each side rendered; `prefix` names the
/// elements (`mutation-7` on the list, `<panel>-entry-7` in a history panel).
pub(crate) fn diff_lines(
    display: &DisplayContext,
    prefix: &str,
    entry: &MutationEntry,
    (records, references): (&bilibi_records::Records, &diff::References),
    old_class: &str,
    new_class: &str,
) -> Result<Vec<DiffLine>> {
    let mut lines = Vec::new();
    for mut row in diff::rows(entry) {
        references.apply(records, entry, &mut row);
        let (old_class, new_class) = if row.sensitive {
            ("", "")
        } else {
            (old_class, new_class)
        };
        lines.push(DiffLine {
            capture_redacted: [&row.old, &row.new].iter().any(|side| {
                matches!(side, diff::DiffValue::Text(value) if value.eq_ignore_ascii_case(bilibi_audit::REDACTED))
            }),
            restricted: if row.withheld {
                render(Restricted::new(format!(
                    "{prefix}-{}-restricted",
                    row.field
                )))?
            } else {
                Html::EMPTY
            },
            old: diff::render_value(
                display,
                &format!("{prefix}-{}-old", row.field),
                &row.old,
                old_class,
            )?,
            new: diff::render_value(
                display,
                &format!("{prefix}-{}-new", row.field),
                &row.new,
                new_class,
            )?,
            label: diff::field_label(records, entry, &row.field),
            field: row.field,
            sensitive: row.sensitive,
            masked: row.masked,
            withheld: row.withheld,
        });
    }
    Ok(lines)
}

enum Cell {
    Occurred(Html),
    Actor(present::ActorCell),
    Event {
        kind: BadgeKind,
        label: String,
    },
    Subject {
        label: String,
        sub: String,
        href: Option<String>,
    },
    Details {
        id: String,
        mutation: i64,
        summary: String,
        open: bool,
        lines: Vec<DiffLine>,
    },
    Trace(Option<String>),
}
#[derive(Template)]
#[template(path = "mutations_cell.html")]
struct CellView {
    cell: Cell,
}

/// `:info` and `:default` are kinds the badge never colours, so they are the plain pill here.
pub(crate) fn event_badge(event: &str) -> (BadgeKind, String) {
    match event {
        "created" => (BadgeKind::Success, "Created".into()),
        "updated" => (BadgeKind::Plain, "Updated".into()),
        "deleted" => (BadgeKind::Danger, "Deleted".into()),
        other => (BadgeKind::Plain, capitalize(other)),
    }
}

pub(crate) fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn row(
    display: &DisplayContext,
    open: bool,
    mutation: &MutationEntry,
    names: &crate::names::Names,
    subject_ctx: &subjects::SubjectContext,
    (records, references): (&bilibi_records::Records, &diff::References),
    resolved: Option<&bilibi_records::Resolved>,
) -> Result<FlexRow> {
    let cell = |cell: Cell| render(CellView { cell });
    let mut flex = FlexRow::new(mutation.id.to_string());
    flex.dom_id = Some(format!("mutations-{}", mutation.id));
    let (kind, label) = event_badge(&mutation.event);
    let (subject_label, subject_sub) =
        subjects::subject(mutation, records, resolved, names, subject_ctx);
    let fields = diff::changed_fields(mutation);
    let details_id = format!("mutation-{}-details", mutation.id);
    let lines = if open && !fields.is_empty() {
        // The list colours the `<code>` wrappers (its template); the values
        // themselves carry no class, as the source's `diff_value` gets none.
        diff_lines(
            display,
            &format!("mutation-{}", mutation.id),
            mutation,
            (records, references),
            "",
            "",
        )?
    } else {
        Vec::new()
    };
    for (column, html) in [
        (
            "occurred_at",
            cell(Cell::Occurred(present::time(
                display,
                &format!("mutation-occurred-{}", mutation.id),
                mutation.occurred_at,
                "",
            )?))?,
        ),
        (
            "actor_type",
            cell(Cell::Actor(present::actor_cell(
                &mutation.into(),
                names,
                mutation.agent_connection_id,
                mutation.agent_permission.as_deref(),
                mutation.client_identity.as_deref(),
                mutation.agent_self_report.as_deref(),
            )))?,
        ),
        ("event", cell(Cell::Event { kind, label })?),
        (
            "auditable_type",
            cell(Cell::Subject {
                label: subject_label,
                sub: subject_sub,
                href: resolved.and_then(|row| row.path.clone()),
            })?,
        ),
        (
            "details",
            cell(Cell::Details {
                id: details_id,
                mutation: mutation.id,
                summary: diff::summary_from_fields(records, mutation, &fields),
                open: open && !fields.is_empty(),
                lines,
            })?,
        ),
        (
            "trace_id",
            cell(Cell::Trace(
                mutation.trace_id.clone().filter(|trace| !trace.is_empty()),
            ))?,
        ),
        // The same muted mono text as the trace: a recorded label, not a link.
        (
            "client_identity",
            cell(Cell::Trace(mutation.client_identity.clone()))?,
        ),
        (
            "agent_self_report",
            cell(Cell::Trace(mutation.agent_self_report.clone()))?,
        ),
    ] {
        flex.slots.insert(column.into(), html);
    }
    Ok(flex)
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "mutations").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "mutations").then_some("Data Mutations")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "mutations" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let html = Mutations::new(self.clone(), request.query)?
                .view(request.db, scope, true)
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
            if request.operation != "mutations" {
                return Err(Error::NotFound);
            }
            let state: Box<dyn LiveState<Scope, Error>> =
                Box::new(Mutations::new(self.clone(), request.query)?);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for Mutations {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut requery = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.list = parse(values)?;
                    self.period.read(values);
                }
                LiveInput::Event(event) => {
                    let get = |key: &str| event.get(key).and_then(Value::as_str);
                    match get("type") {
                        Some("filters") => self.list.apply_filters(
                            &params::form_values_checked(event, FILTERS_FORM, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ),
                        Some("page") => self.list.put_page(get("page")),
                        Some("grid") => {
                            let values: HashMap<String, String> = event
                                .as_object()
                                .into_iter()
                                .flatten()
                                .filter_map(|(key, value)| {
                                    Some((key.clone(), value.as_str()?.to_owned()))
                                })
                                .collect();
                            match self.columns.handle(&values) {
                                ColumnsOutcome::Sort(key) => {
                                    if !self.list.next_sort(&key) {
                                        return Err(Error::Invalid);
                                    }
                                }
                                ColumnsOutcome::Update => requery = false,
                                ColumnsOutcome::Noop => {}
                            }
                        }
                        Some("toggle_details") => {
                            let id = get("id")
                                .and_then(|id| id.parse::<i64>().ok())
                                .filter(|id| *id > 0)
                                .ok_or(Error::Invalid)?;
                            if !self.open.remove(&id) {
                                self.open.insert(id);
                            }
                            requery = false;
                        }
                        Some("browser_timezone") => self.period.browser_timezone(get("timezone")),
                        Some(kind) => {
                            let display = {
                                let client = request.db.get().await?;
                                self.pages.display(&**client, request.scope).await?
                            };
                            match self.period.event(kind, event, &display)? {
                                Some(Changed::Applied) => self.list.put_page(Some("1")),
                                Some(Changed::Control) => requery = false,
                                None => return Err(Error::Invalid),
                            }
                        }
                        None => return Err(Error::Invalid),
                    }
                }
            }
            let html = self.view(request.db, request.scope, requery).await?;
            let mut query = self.list.to_params();
            query.extend(self.period.url());
            Ok(LiveBody {
                html,
                query,
                ..LiveBody::default()
            })
        })
    }
}
