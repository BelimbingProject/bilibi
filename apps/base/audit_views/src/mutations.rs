//! `/audit/mutations` (`base/audit_views.pages`, operation `mutations`): the
//! tenant's data changes, newest first.
//!
//! The route guard checks `admin.audit.log.list` on every request and live
//! event. The values of a field the record's owner withholds from this reader
//! leave the entry before it is drawn (`bilibi_authz::fields::withheld_by_record_type`
//! over the field catalog's record types), so the list never shows a value the
//! record's own page would not.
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
    period::{Changed, ListPeriod},
    present,
};
use askama::Template;
use bilibi_audit::{MutationEntry, MutationPage, MutationQuery, MAX_PAGE_SIZE};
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
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::SystemTime,
};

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
        filters: BTreeMap::from([(
            "event".into(),
            Filter::one_of(&["", "created", "updated", "deleted"], ""),
        )]),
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

/// Reads the reader's withheld fields for the kinds on this page and takes
/// their values out of each entry, the one place a stored mutation becomes a
/// read model for a screen.
pub(crate) async fn withhold(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    entries: &mut [MutationEntry],
) -> Result<()> {
    let kinds: Vec<&str> = entries
        .iter()
        .map(|entry| entry.auditable_type.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let withheld = bilibi_authz::fields::withheld_by_record_type(client, scope, &kinds).await?;
    if withheld.is_empty() {
        return Ok(());
    }
    // A masked field shows its partial old and new values (ADR 05); only the
    // rest of what is restricted is taken out.
    let masked = bilibi_authz::fields::masked_by_record_type(client, scope, &kinds).await?;
    for entry in entries {
        let masks = masked.get(&entry.auditable_type);
        // A masked change whose partial values read the same (two emails at
        // one domain) would vanish from the diff; it shows as withheld instead.
        let mut collapsed = std::collections::HashSet::new();
        if let Some(masks) = masks {
            let before: Vec<(String, Option<Value>, Option<Value>)> = masks
                .keys()
                .map(|field| {
                    (
                        field.clone(),
                        entry.old_values.get(field).cloned(),
                        entry.new_values.get(field).cloned(),
                    )
                })
                .collect();
            bilibi_authz::fields::apply_masks(&mut entry.old_values, masks);
            bilibi_authz::fields::apply_masks(&mut entry.new_values, masks);
            for (field, old, new) in before {
                if old != new && entry.old_values.get(&field) == entry.new_values.get(&field) {
                    collapsed.insert(field);
                }
            }
        }
        if let Some(fields) = withheld.get(&entry.auditable_type) {
            let fields: std::collections::HashSet<String> = fields
                .iter()
                .filter(|field| {
                    collapsed.contains(*field) || !masks.is_some_and(|m| m.contains_key(*field))
                })
                .cloned()
                .collect();
            entry.withhold(&fields);
            withhold_custom(entry, &fields);
        }
    }
    Ok(())
}

/// Owners audit a record's tenant custom values as one `custom_fields` object
/// (Custom Fields README), while a restriction names the field `cf_<key>`. A
/// withheld custom field leaves that object too; a change to it still shows as
/// a withheld `custom_fields.<key>` row, and an object left empty goes.
fn withhold_custom(entry: &mut MutationEntry, fields: &std::collections::HashSet<String>) {
    const NESTED: &str = "custom_fields";
    let mut emptied = false;
    for key in fields
        .iter()
        .filter_map(|field| bilibi_grid::custom_key(field))
    {
        let value = |values: &Value| {
            values
                .get(NESTED)
                .and_then(|custom| custom.get(key))
                .cloned()
        };
        let (old, new) = (value(&entry.old_values), value(&entry.new_values));
        if old.is_none() && new.is_none() {
            continue;
        }
        for values in [&mut entry.old_values, &mut entry.new_values] {
            if let Some(Value::Object(custom)) = values.get_mut(NESTED) {
                custom.remove(key);
            }
        }
        emptied = true;
        if entry.event != "updated" || old != new {
            entry.withheld.push(format!("{NESTED}.{key}"));
        }
    }
    if emptied {
        for values in [&mut entry.old_values, &mut entry.new_values] {
            if let Value::Object(object) = values {
                if object
                    .get(NESTED)
                    .and_then(Value::as_object)
                    .is_some_and(serde_json::Map::is_empty)
                {
                    object.remove(NESTED);
                }
            }
        }
        entry.withheld.sort();
    }
}

impl Mutations {
    pub(crate) fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            pages,
            list: parse(query)?,
            period: ListPeriod::new("mutations-period", query),
            columns: ListColumns::mount("mutations-table", builtins())
                .map_err(|_| Error::Internal)?,
            open: HashSet::new(),
            shown: None,
        })
    }

    fn query(&self, since: SystemTime, until: SystemTime) -> MutationQuery {
        MutationQuery {
            search: self.list.search.clone(),
            event: self.list.filters["event"].clone(),
            since,
            until,
            descending: self.list.sort_dir != Some(SortDir::Asc),
            page: self.list.page,
            page_size: self.list.page_size.min(MAX_PAGE_SIZE),
        }
    }

    /// Reads the page and the reader's clock. An out-of-range page lands on
    /// the last real page instead of an empty one with no pager.
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let client = db.get_mut().await?;
        let display = self.pages.display(&**client, scope).await?;
        let (since, until, range_error) = self.period.resolve(&display);
        let mut page =
            bilibi_audit::list_mutations(&mut *client, scope, &self.query(since, until)).await?;
        // A read that timed out has no total to clamp against.
        if !page.timed_out
            && self
                .list
                .clamp_to_last_page(page.total_entries.div_ceil(self.list.page_size), true)
        {
            page = bilibi_audit::list_mutations(&mut *client, scope, &self.query(since, until))
                .await?;
        }
        // The rows changed: ListColumns forgets an unfinished add box, and an
        // open diff belongs to a row no longer shown.
        self.columns
            .load(&page.entries, |mutation| mutation.id.to_string());
        let ids: HashSet<i64> = page.entries.iter().map(|entry| entry.id).collect();
        self.open.retain(|id| ids.contains(id));
        self.shown = Some(Shown {
            page,
            display,
            range_error,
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
            withhold(&**client, scope, &mut entries).await?;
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
        let mut paths = std::collections::HashMap::<(&str, &str), String>::new();
        for (reference, row) in refs.iter().zip(resolved) {
            if let Some(path) = row.path {
                paths.insert((reference.kind.as_str(), reference.id.as_str()), path);
            }
        }
        let names = {
            let client = db.get().await?;
            let mut ids = Vec::new();
            for mutation in &entries {
                if mutation.actor_id > 0 {
                    ids.push(mutation.actor_id);
                }
                if let Some(id) = mutation.impersonator_id.filter(|id| *id > 0) {
                    ids.push(id);
                }
            }
            crate::names::Names::read(&self.pages.directory, &**client, scope, ids).await
        };
        let mut rows = Vec::new();
        for mutation in &entries {
            let href = paths
                .get(&(
                    mutation.auditable_type.as_str(),
                    mutation.auditable_id.as_str(),
                ))
                .cloned();
            rows.push(row(
                &shown.display,
                self.open.contains(&mutation.id),
                mutation,
                &names,
                href,
            )?);
        }
        let mut table = FlexTable::new("mutations-table", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.add_query = &self.columns.add_query;
        table.framed = false;
        table.caption = "Data mutations";
        if shown.page.total_entries == 0 {
            let narrowed = !(self.list.search.is_empty() && self.list.filters["event"].is_empty());
            table.empty = Some(TableEmpty::Content(Html::text(if shown.page.timed_out {
                "Nothing to show: the search was stopped before it finished."
            } else if narrowed {
                "No data changes in this period match the filters."
            } else {
                "No data changes in this period. Choose a longer period to see earlier ones."
            })));
        }
        let pagination = render(Pagination::new(
            "mutations-pagination",
            PageCounts::new(
                self.list.page,
                self.list.page_size,
                shown.page.total_entries,
            ),
            &PAGE_SIZES,
        ))?;
        MutationsView {
            toolbar,
            period: render(self.period.filter.clone())?,
            range_error: shown.range_error,
            timed_out: shown.page.timed_out,
            more: shown.page.more,
            table: render(table)?,
            pagination,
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
    timed_out: bool,
    more: bool,
    table: Html,
    pagination: Html,
}

/// One rendered field of an open diff.
pub(crate) struct DiffLine {
    pub field: String,
    pub sensitive: bool,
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
    old_class: &str,
    new_class: &str,
) -> Result<Vec<DiffLine>> {
    let mut lines = Vec::new();
    for row in diff::rows(entry) {
        let (old_class, new_class) = if row.sensitive {
            ("", "")
        } else {
            (old_class, new_class)
        };
        lines.push(DiffLine {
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
            field: row.field,
            sensitive: row.sensitive,
            withheld: row.withheld,
        });
    }
    Ok(lines)
}

enum Cell {
    Occurred(Html),
    Actor {
        label: String,
        sub: String,
        permission: Option<&'static str>,
        ai: bool,
    },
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

/// The last segment of a PHP or Elixir module name (`App\Models\Company`,
/// `Core.Company`), or the kind as recorded.
fn short_type(kind: &str) -> &str {
    kind.rsplit(['\\', '.']).next().unwrap_or(kind)
}

fn subject_label(mutation: &MutationEntry) -> String {
    if let Some(identifier) = mutation
        .subject_identifier
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        return identifier.to_owned();
    }
    if let Some(name) = mutation
        .subject_name
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        return name.to_owned();
    }
    short_type(&mutation.auditable_type).to_owned()
}

fn subject_sub(mutation: &MutationEntry) -> String {
    format!(
        "{} #{}",
        short_type(&mutation.auditable_type),
        mutation.auditable_id
    )
}

fn row(
    display: &DisplayContext,
    open: bool,
    mutation: &MutationEntry,
    names: &crate::names::Names,
    href: Option<String>,
) -> Result<FlexRow> {
    let cell = |cell: Cell| render(CellView { cell });
    let mut flex = FlexRow::new(mutation.id.to_string());
    flex.dom_id = Some(format!("mutations-{}", mutation.id));
    let (kind, label) = event_badge(&mutation.event);
    let fields = diff::changed_fields(mutation);
    let details_id = format!("mutation-{}-details", mutation.id);
    let lines = if open && !fields.is_empty() {
        // The list colours the `<code>` wrappers (its template); the values
        // themselves carry no class, as the source's `diff_value` gets none.
        diff_lines(
            display,
            &format!("mutation-{}", mutation.id),
            mutation,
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
            cell(Cell::Actor {
                label: present::actor_label(&mutation.into(), names.get(mutation.actor_id)),
                sub: present::actor_sub(
                    &mutation.into(),
                    mutation.impersonator_id.and_then(|id| names.get(id)),
                ),
                permission: crate::permission_label(mutation.agent_permission.as_deref()),
                ai: present::acted_through_ai(
                    mutation.agent_permission.as_deref(),
                    mutation.client_identity.as_deref(),
                    mutation.agent_self_report.as_deref(),
                ),
            })?,
        ),
        ("event", cell(Cell::Event { kind, label })?),
        (
            "auditable_type",
            cell(Cell::Subject {
                label: subject_label(mutation),
                sub: subject_sub(mutation),
                href,
            })?,
        ),
        (
            "details",
            cell(Cell::Details {
                id: details_id,
                mutation: mutation.id,
                summary: diff::summary_from_fields(&fields),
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
