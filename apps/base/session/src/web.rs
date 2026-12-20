//! `/system/sessions`, the signed-in account's `/settings/sessions`, and the
//! dashboard stats panel.
//!
//! The list is platform-global and payload-free. Each row names the signed-in
//! user through the PrincipalDirectory seam: a user in the actor's tenant shows
//! their name, one outside it keeps `User <id>` rather than leaking a name
//! across the boundary. Sorting the user column sorts `user_id`, not names.
//!
//! The shared dialog holds the listed session it describes. On confirmation,
//! the page passes that session's key to `SessionWriter`, which re-authorizes
//! the write and resolves the target. The key is a digest of the stored ID,
//! so the bearer token stays out of the operator's DOM. The page refuses the
//! caller's own session before opening a dialog.
use crate::{
    client_name, contributions::PATH, ListQuery, OwnSummary, SessionWriteError, SessionWriter,
    Sessions, SortBy, Summary, LIST, MANAGE, OWN_SIGN_OUT, OWN_SIGN_OUT_OTHERS, PAGE_SIZES,
    TERMINATE,
};
use askama::Template;
use bilibi_authz::{authorize_operator, effective_capabilities};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_locale::Locales;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::{InvalidPageSize, ParamNames, FILTERS_FORM},
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, ColumnType,
    ColumnsOutcome, ConfirmDialog, FilterToolbar, FlashGroup, FlashMap, FlexRow, FlexTable, Header,
    Html, IconButton, IconKind, Instant, ListColumns, ListSpec, ListState, PageCounts, Pagination,
    SettingsTab, SortDir, StatItem, StatStrip, StatusKind, TableEmpty, ToolbarControl, NO_FLASH,
};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
    time::SystemTime,
};

bilibi_table_columns::table_columns! { "base/session",
    static SESSIONS = bilibi_table_columns::TableColumns::new("sessions")
        .unscoped("The page lists every tenant's sessions to its own operators")
        .labels(&[
            ("authentication_authority", "Signed in through"),
            ("company_id", "Working at"),
            ("held_company_id", "Company before signing in as them"),
            ("impersonator_id", "Signed in as them"),
            ("stepped_up_at", "Last 2FA check"),
            ("step_up_used_at", "2FA check used"),
            ("step_up_spent_at", "2FA check ended"),
            ("ended_reason", "Why it ended"),
            ("authentication_tenant_id", "Sign-in tenant"),
            ("authentication_company_id", "Sign-in company"),
        ])
        .references(&[
            ("tenant_id", "tenants"),
            ("authentication_tenant_id", "tenants"),
            ("authentication_company_id", "companies"),
        ])
        .exclude(&[
            ("id", "Identifies a live sign-in"),
            ("csrf", "Protects a live sign-in"),
        ])
        .shown(&[("place", "ip_address")]);
    static OWN = bilibi_table_columns::TableColumns::new("sessions")
        .labels(&[
            ("authentication_authority", "Signed in through"),
            ("company_id", "Working at"),
            ("held_company_id", "Company before signing in as them"),
            ("impersonator_id", "Signed in as them"),
            ("stepped_up_at", "Last 2FA check"),
            ("step_up_used_at", "2FA check used"),
            ("step_up_spent_at", "2FA check ended"),
            ("ended_reason", "Why it ended"),
            ("authentication_tenant_id", "Sign-in tenant"),
            ("authentication_company_id", "Sign-in company"),
        ])
        .references(&[
            ("authentication_tenant_id", "tenants"),
            ("authentication_company_id", "companies"),
        ])
        .exclude(&[
            ("id", "Identifies a live sign-in"),
            ("csrf", "Protects a live sign-in"),
        ])
        .shown(&[
            ("signed_in_at", "signed_in"),
            ("place", "ip_address"),
            ("user_agent", "device"),
            ("user_id", "device"),
        ]);
}

const DENIED: &str = "You do not have permission to terminate sessions.";
const CURRENT: &str = "You cannot terminate your current session.";
const USER_AGENT_SHOWN: usize = 80;

#[derive(Template)]
#[template(
    source = r#"<span class="block tabular-nums text-ink-muted">{{ address }}</span>{% if let Some(place) = place %}<span class="block text-xs text-ink-subtle">{{ place }}</span>{% endif %}"#,
    ext = "html"
)]
struct AddressCell<'a> {
    address: &'a str,
    place: Option<&'a str>,
}

fn address_cell(address: Option<&str>, place: Option<&str>) -> Html {
    Html::render(&AddressCell {
        address: address.unwrap_or("—"),
        place,
    })
    .expect("address cell template")
}

/// The query names (`search`, `sort`, `dir`, `page`, `per_page`), with
/// defaults left out of the URL as its `sessions_path/1` does.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("user_id".into(), SortDir::Asc),
            ("ip_address".into(), SortDir::Asc),
            ("user_agent".into(), SortDir::Asc),
            ("last_activity".into(), SortDir::Desc),
        ]),
        default_sort: Some("last_activity".into()),
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: "per_page".into(),
        page_size_aliases: vec!["perPage".into(), "page_size".into()],
        invalid_page_size: InvalidPageSize::Default,
        param_names: ParamNames {
            search: "search".into(),
            page: "page".into(),
            sort_by: "sort".into(),
            sort_dir: "dir".into(),
        },
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("session list spec")
});

static OWN_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("device".into(), SortDir::Asc),
            ("ip_address".into(), SortDir::Asc),
            ("signed_in".into(), SortDir::Desc),
            ("last_activity".into(), SortDir::Desc),
        ]),
        default_sort: Some("last_activity".into()),
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        param_names: ParamNames {
            search: "search".into(),
            page: "page".into(),
            sort_by: "sort".into(),
            sort_dir: "dir".into(),
        },
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("own session list spec")
});

/// The list's own columns: the sortable ones keep the
/// source's sort keys and button ids.
fn builtins() -> Vec<BuiltinColumn> {
    let sortable = |id: &str, label: &str, kind| {
        let mut column = BuiltinColumn::new(id, label).sortable(id);
        column.kind = kind;
        column.sort_id = Some(format!("sessions-sort-{id}"));
        column
    };
    vec![
        sortable("user_id", "User", ColumnType::String),
        sortable("ip_address", "IP address", ColumnType::String),
        sortable("user_agent", "User Agent", ColumnType::String),
        sortable("last_activity", "Last Activity", ColumnType::Datetime),
        BuiltinColumn::new("status", "Status"),
    ]
}

fn own_builtins() -> Vec<BuiltinColumn> {
    let sortable = |id: &str, label: &str, kind| {
        let mut column = BuiltinColumn::new(id, label).sortable(id);
        column.kind = kind;
        column.sort_id = Some(format!("own-sessions-sort-{id}"));
        column
    };
    vec![
        sortable("device", "Device", ColumnType::String),
        sortable("ip_address", "IP address", ColumnType::String),
        sortable("signed_in", "Signed In", ColumnType::Datetime),
        sortable("last_activity", "Last Active", ColumnType::Datetime),
        BuiltinColumn::new("status", "Status"),
    ]
}

struct Core {
    sessions: Arc<Sessions>,
    directory: Arc<PrincipalDirectory>,
    display: Arc<DisplayPolicy>,
    locales: Arc<Locales>,
    writer: Arc<dyn SessionWriter>,
}
pub(crate) struct Pages(Arc<Core>);
impl Pages {
    pub fn new(
        sessions: Arc<Sessions>,
        directory: Arc<PrincipalDirectory>,
        display: Arc<DisplayPolicy>,
        locales: Arc<Locales>,
        writer: Arc<dyn SessionWriter>,
    ) -> Self {
        Self(Arc::new(Core {
            sessions,
            directory,
            display,
            locales,
            writer,
        }))
    }
}

#[derive(Template)]
#[template(path = "sessions.html")]
struct IndexView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    toolbar: Html,
    card: Html,
    dialog: Html,
}

struct Index {
    core: Arc<Core>,
    state: ListState,
    /// The column arrangement and row height, kept while mounted.
    columns: ListColumns,
    /// The rows last shown, by key: a termination request names one of these.
    rows: Vec<Summary>,
    pending: Option<Summary>,
    flash: Option<(StatusKind, String)>,
}
impl Index {
    fn new(core: Arc<Core>, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            core,
            state: parse(query)?,
            // columns: SESSIONS
            columns: ListColumns::mount("sessions", builtins()).map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            pending: None,
            flash: None,
        })
    }
}
fn parse(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)
}
fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
fn sort_by(state: &ListState) -> SortBy {
    match state.sort_by.as_deref() {
        Some("user_id") => SortBy::UserId,
        Some("ip_address") => SortBy::IpAddress,
        Some("user_agent") => SortBy::UserAgent,
        _ => SortBy::LastActivity,
    }
}
/// Relative activity, pluralised per unit as Belimbing's
/// `diffForHumans()` is: a session last seen 30 hours ago reads "1 day ago".
fn relative_activity(seconds: i64) -> String {
    let delta = seconds.max(0);
    let ago = |count: i64, unit: &str| {
        if count == 1 {
            format!("1 {unit} ago")
        } else {
            format!("{count} {unit}s ago")
        }
    };
    if delta < 60 {
        "just now".into()
    } else if delta < 3_600 {
        ago(delta / 60, "minute")
    } else if delta < 86_400 {
        ago(delta / 3_600, "hour")
    } else {
        ago(delta / 86_400, "day")
    }
}
fn truncate_agent(agent: &str) -> String {
    if agent.chars().count() > USER_AGENT_SHOWN {
        let shown: String = agent.chars().take(USER_AGENT_SHOWN).collect();
        format!("{shown}...")
    } else {
        agent.to_owned()
    }
}
/// The dialog names the session the way its row does, so the operator can
/// match the two: who holds it and from where.
fn session_name(session: &Summary, names: &HashMap<i64, String>) -> String {
    format!(
        "The {} session from {}",
        user_label(session, names),
        session
            .ip_address
            .as_deref()
            .unwrap_or("an unknown address")
    )
}
fn user_label(session: &Summary, names: &HashMap<i64, String>) -> String {
    names
        .get(&session.user_id)
        .cloned()
        .unwrap_or_else(|| format!("User {}", session.user_id))
}

impl Index {
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }
    /// The logged operator decision for one command. A refusal is a flash.
    async fn allowed(&mut self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        match authorize_operator(&**client, scope, MANAGE).await {
            Ok(_) => Ok(true),
            Err(Error::Forbidden) => {
                self.flash(StatusKind::Error, DENIED);
                Ok(false)
            }
            Err(error) => Err(error),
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
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "sort" => {
                if !self.state.next_sort(get("sort").unwrap_or_default()) {
                    return Err(Error::Invalid);
                }
            }
            "page" => self.state.put_page(get("page")),
            "grid" => match self.columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(column) => {
                    if !self.state.next_sort(&column) {
                        return Err(Error::Invalid);
                    }
                }
                ColumnsOutcome::Update | ColumnsOutcome::Noop => {}
            },
            "clear-flash" => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| Some(kind.name()) == get("key"))
                {
                    self.flash = None;
                }
            }
            "request_terminate" => {
                let key = get("key").unwrap_or_default().to_owned();
                if !self.allowed(db, scope).await? {
                    return Ok(());
                }
                let client = db.get().await?;
                let current = self.core.sessions.identify(&**client, scope).await?;
                let session = self.rows.iter().find(|row| row.key() == key).cloned();
                match session {
                    Some(session) if session.id == current => {
                        self.flash(StatusKind::Error, CURRENT)
                    }
                    Some(session) => {
                        self.flash = None;
                        self.pending = Some(session);
                    }
                    // Gone since the list was drawn: the redraw shows that.
                    None => {}
                }
            }
            "cancel_terminate" => self.pending = None,
            "terminate" => {
                // The refusal comes first, so a revoked operator hears it even
                // from a forged event.
                if !self.allowed(db, scope).await? {
                    return Ok(());
                }
                let Some(session) = self.pending.take() else {
                    return Ok(());
                };
                match self
                    .core
                    .writer
                    .submit(
                        db,
                        scope,
                        credential,
                        "terminate",
                        TERMINATE,
                        json!({ "session_key": session.key() }),
                    )
                    .await
                {
                    Ok(_) => self.flash(StatusKind::Success, "Session terminated."),
                    Err(SessionWriteError::NotFound) => {
                        self.flash(StatusKind::Info, "That session had already ended.")
                    }
                    Err(SessionWriteError::CurrentSession) => {
                        self.flash(StatusKind::Error, CURRENT)
                    }
                    Err(SessionWriteError::Forbidden) => self.flash(StatusKind::Error, DENIED),
                    Err(SessionWriteError::Database(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized)
                    }
                    Err(SessionWriteError::Database(_)) => self.flash(
                        StatusKind::Error,
                        "The session store is unavailable; nothing was terminated.",
                    ),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let core = self.core.clone();
        let client = db.get().await?;
        let current = core.sessions.identify(&**client, scope).await?;
        let can_manage = effective_capabilities(&**client, scope)
            .await?
            .contains(MANAGE);
        let mut query = ListQuery {
            search: Some(self.state.search.clone()),
            page: self.state.page,
            page_size: self.state.page_size,
            sort_by: sort_by(&self.state),
            descending: self.state.sort_dir == Some(SortDir::Desc),
        };
        let mut page = core.sessions.list(&**client, &query).await?;
        let mut counts = PageCounts::new(query.page, query.page_size, page.total_entries);
        if self.state.clamp_to_last_page(counts.total_pages, true) {
            query.page = self.state.page;
            page = core.sessions.list(&**client, &query).await?;
            counts = PageCounts::new(query.page, query.page_size, page.total_entries);
        }
        let names = self.names(client, scope, &page.entries).await?;
        self.rows = page.entries.clone();
        if self.pending.as_ref().is_some_and(|held| held.id == current) {
            self.pending = None;
        }

        let header = render(Header {
            title: Html::text("Sessions"),
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "sessions-filters",
            vec![ToolbarControl::search(
                "sessions-search",
                "search",
                "Search sessions",
                &form["search"],
                "Search by IP address, place or user agent...",
            )],
        ))?;
        let mut rows = Vec::with_capacity(page.entries.len());
        for session in &page.entries {
            let key = session.key();
            let is_current = session.id == current;
            let agent = session.user_agent.as_deref().unwrap_or("—");
            let status = if is_current {
                render(Badge::status(BadgeKind::Success, "Current"))?
            } else {
                Html::EMPTY
            };
            let actions = if can_manage && !is_current {
                let id = format!("sessions-terminate-{key}");
                render(IconButton {
                    id: &id,
                    kind: IconKind::Danger,
                    event: "request_terminate",
                    name: "key",
                    value: &key,
                    ..IconButton::new("x-circle", "Terminate session")
                })?
            } else {
                Html::EMPTY
            };
            let mut row = FlexRow::new(key.clone())
                .slot("user_id", Html::text(&user_label(session, &names)))
                .slot(
                    "ip_address",
                    address_cell(session.ip_address.as_deref(), session.place.as_deref()),
                )
                .slot(
                    "user_agent",
                    Html::raw(format!(
                        "<span class=\"max-w-xs truncate text-ink-muted\" title=\"{}\">{}</span>",
                        Html::text(agent),
                        Html::text(&truncate_agent(agent))
                    )),
                )
                .slot(
                    "last_activity",
                    Html::raw(format!(
                        "<span class=\"text-ink-muted\">{}</span>",
                        Html::text(&relative_activity(session.idle_seconds))
                    )),
                )
                .slot("status", status);
            row.dom_id = Some(format!("sessions-{key}"));
            row.actions = actions;
            rows.push(row);
        }
        let keys = page
            .entries
            .iter()
            .map(|session| (session.key(), session.id.clone()));
        SESSIONS
            .load_keyed(db, scope, &mut self.columns, keys)
            .await?;
        let mut table = FlexTable::new("sessions", self.columns.flex_columns(), rows)
            .sorted(self.state.sort_by.as_deref(), self.state.sort_dir)
            .pagination(Pagination::new("sessions-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.caption = "Sessions";
        table.framed = false;
        table.actions = can_manage;
        if page.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text("No sessions found.")));
        }
        let card = render(Card {
            id: "sessions-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let dialog = match &self.pending {
            Some(session) => {
                let consequence = format!("{} will be terminated.", session_name(session, &names));
                render(ConfirmDialog{ id: "terminate-session-confirm",
                    consequence: &consequence,
                    detail: "Whoever holds it is signed out on that device at once and must sign in again. This cannot be undone.",
                    confirm: "Terminate",
                    working: "Terminating…",
                    confirm_event: "terminate",
                    cancel_event: "cancel_terminate",
                }.destructive())?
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
        IndexView {
            flash,
            header,
            toolbar,
            card,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// Names through the directory, which owns provider resolution and the
    /// candidate ceiling: a page is at most 300 rows, far below it, so an
    /// error here is a defect, not a state to recover from.
    async fn names(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        rows: &[Summary],
    ) -> Result<HashMap<i64, String>> {
        let mut candidates: Vec<PrincipalRef> = rows
            .iter()
            .map(|row| PrincipalRef::new(PrincipalKind::User, row.user_id))
            .collect::<std::result::Result<_, _>>()
            .map_err(|_| Error::Internal)?;
        candidates.sort_by_key(|principal| principal.id());
        candidates.dedup();
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }
        let ranked = self
            .core
            .directory
            .rank(client, scope, &candidates, &Query::default())
            .await
            .map_err(|_| Error::Internal)?;
        Ok(ranked
            .named
            .into_iter()
            .map(|named| (named.principal.id(), named.name))
            .collect())
    }
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.state = parse(values)?,
                LiveInput::Event(value) => {
                    self.event(db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                rows: self.rows.len(),
                ..LiveBody::default()
            })
        })
    }
}

#[derive(Template)]
#[template(path = "own_sessions.html")]
struct OwnView {
    flash: Html,
    header: Html,
    current: SettingsTab,
    toolbar: Html,
    card: Html,
    dialog: Html,
}

#[derive(Clone)]
enum OwnPending {
    One(OwnSummary),
    Others(usize),
}

struct Own {
    core: Arc<Core>,
    state: ListState,
    columns: ListColumns,
    rows: Vec<OwnSummary>,
    pending: Option<OwnPending>,
    flash: Option<(StatusKind, String)>,
}

impl Own {
    fn new(core: Arc<Core>, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            core,
            state: ListState::parse(query, OWN_SPEC.clone()).map_err(|_| Error::Internal)?,
            // columns: OWN
            columns: ListColumns::mount("own-sessions", own_builtins())
                .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            pending: None,
            flash: None,
        })
    }

    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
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
            "sort" => {
                if !self.state.next_sort(get("sort").unwrap_or_default()) {
                    return Err(Error::Invalid);
                }
            }
            "page" => self.state.put_page(get("page")),
            "grid" => match self.columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(column) => {
                    if !self.state.next_sort(&column) {
                        return Err(Error::Invalid);
                    }
                }
                ColumnsOutcome::Update | ColumnsOutcome::Noop => {}
            },
            "clear-flash" => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| Some(kind.name()) == get("key"))
                {
                    self.flash = None;
                }
            }
            "request_sign_out" => {
                let key = get("key").unwrap_or_default();
                let client = db.get().await?;
                let current = self.core.sessions.identify(&**client, scope).await?;
                self.pending = self
                    .rows
                    .iter()
                    .find(|row| row.key() == key && row.id != current)
                    .cloned()
                    .map(OwnPending::One);
            }
            "request_sign_out_others" => {
                let client = db.get().await?;
                let current = self.core.sessions.identify(&**client, scope).await?;
                let count = self.rows.iter().filter(|row| row.id != current).count();
                self.pending = (count > 0).then_some(OwnPending::Others(count));
            }
            "cancel_sign_out" => self.pending = None,
            "sign_out" => {
                let Some(OwnPending::One(session)) = self.pending.take() else {
                    return Ok(());
                };
                match self
                    .core
                    .writer
                    .submit(
                        db,
                        scope,
                        credential,
                        "sign_out",
                        OWN_SIGN_OUT,
                        json!({ "session_key": session.key() }),
                    )
                    .await
                {
                    Ok(_) => self.flash(StatusKind::Success, "Session signed out."),
                    Err(SessionWriteError::NotFound) => {
                        self.flash(StatusKind::Info, "That session had already ended.")
                    }
                    Err(SessionWriteError::CurrentSession) => self.flash(
                        StatusKind::Error,
                        "This device stays signed in from this page.",
                    ),
                    Err(SessionWriteError::Forbidden) => return Err(Error::Forbidden),
                    Err(SessionWriteError::Database(error)) => return Err(error),
                }
            }
            "sign_out_others" => {
                let Some(OwnPending::Others(_)) = self.pending.take() else {
                    return Ok(());
                };
                match self
                    .core
                    .writer
                    .submit(
                        db,
                        scope,
                        credential,
                        "sign_out_others",
                        OWN_SIGN_OUT_OTHERS,
                        json!({}),
                    )
                    .await
                {
                    Ok(value) => {
                        let count = value
                            .get("signed_out_count")
                            .and_then(Value::as_u64)
                            .ok_or(Error::Internal)?;
                        self.flash(
                            StatusKind::Success,
                            if count == 1 {
                                "1 other session signed out.".to_owned()
                            } else {
                                format!("{count} other sessions signed out.")
                            },
                        );
                    }
                    Err(SessionWriteError::Forbidden) => return Err(Error::Forbidden),
                    Err(SessionWriteError::Database(error)) => return Err(error),
                    Err(_) => return Err(Error::Internal),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn display(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<DisplayContext> {
        let locale = self.core.locales.resolve(client, scope, None).await?.locale;
        self.core.display.display(client, scope, None, locale).await
    }

    fn instant(display: &DisplayContext, at: SystemTime) -> Result<Instant> {
        let at = Timestamp::try_from(at).map_err(|_| Error::Internal)?;
        let rendered = display.render(at, Format::DateTime, Precision::Minute);
        Ok(Instant::new(
            &rendered.iso,
            &rendered.text,
            &rendered.company,
            &rendered.utc,
            rendered.mode.as_str(),
        ))
    }

    fn compare(a: &OwnSummary, b: &OwnSummary, field: &str) -> Ordering {
        match field {
            "device" => {
                client_name(a.user_agent.as_deref()).cmp(&client_name(b.user_agent.as_deref()))
            }
            "ip_address" => a.ip_address.cmp(&b.ip_address),
            "signed_in" => a.signed_in_at.cmp(&b.signed_in_at),
            _ => a.last_activity.cmp(&b.last_activity),
        }
        .then_with(|| a.id.cmp(&b.id))
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let client = db.get().await?;
        let current = self.core.sessions.identify(&**client, scope).await?;
        let display = self.display(&**client, scope).await?;
        self.rows = self.core.sessions.own_sessions(&**client, scope).await?;
        let query = self.state.search.trim().to_lowercase();
        let mut visible: Vec<OwnSummary> = self
            .rows
            .iter()
            .filter(|row| {
                query.is_empty()
                    || client_name(row.user_agent.as_deref())
                        .to_lowercase()
                        .contains(&query)
                    || row
                        .ip_address
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&query)
                    || row
                        .place
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase()
                        .contains(&query)
            })
            .cloned()
            .collect();
        let field = self.state.sort_by.as_deref().unwrap_or("last_activity");
        visible.sort_by(|a, b| Self::compare(a, b, field));
        if self.state.sort_dir == Some(SortDir::Desc) {
            visible.reverse();
        }
        let mut counts =
            PageCounts::new(self.state.page, self.state.page_size, visible.len() as u64);
        if self.state.clamp_to_last_page(counts.total_pages, true) {
            counts = PageCounts::new(self.state.page, self.state.page_size, visible.len() as u64);
        }
        let start = self.state.offset() as usize;
        let shown: Vec<OwnSummary> = visible
            .into_iter()
            .skip(start)
            .take(self.state.page_size as usize)
            .collect();
        let mut rows = Vec::with_capacity(shown.len());
        for session in &shown {
            let key = session.key();
            let is_current = session.id == current;
            let device = client_name(session.user_agent.as_deref());
            let mut row = FlexRow::new(&key)
                .slot("device", Html::text(&device))
                .slot(
                    "ip_address",
                    address_cell(session.ip_address.as_deref(), session.place.as_deref()),
                )
                .slot(
                    "status",
                    if is_current {
                        render(Badge::status(BadgeKind::Success, "This device"))?
                    } else {
                        Html::EMPTY
                    },
                );
            row.cells.insert(
                "signed_in".into(),
                bilibi_ui::flex_table::Cell::instant(Self::instant(
                    &display,
                    session.signed_in_at,
                )?),
            );
            row.cells.insert(
                "last_activity".into(),
                bilibi_ui::flex_table::Cell::instant(Self::instant(
                    &display,
                    session.last_activity,
                )?),
            );
            if !is_current {
                // Signing a session out acts on the row itself, so it is the
                // row's own icon (DESIGN.md, Lists, Row actions).
                row.actions = render(IconButton {
                    id: &format!("own-session-{key}-sign-out"),
                    kind: IconKind::Danger,
                    title: "Sign out",
                    event: "request_sign_out",
                    name: "key",
                    value: &key,
                    ..IconButton::new("arrow-right-on-rectangle", &format!("Sign out {device}"))
                })?;
            }
            row.dom_id = Some(format!("own-session-{key}"));
            rows.push(row);
        }
        let keys = shown
            .iter()
            .map(|session| (session.key(), session.id.clone()));
        OWN.load_keyed(db, scope, &mut self.columns, keys).await?;
        let mut table = FlexTable::new("own-sessions", self.columns.flex_columns(), rows)
            .sorted(self.state.sort_by.as_deref(), self.state.sort_dir)
            .pagination(Pagination::new(
                "own-sessions-pagination",
                counts,
                &PAGE_SIZES,
            ));
        self.columns.apply_to(&mut table);
        table.caption = "Your sessions";
        table.framed = false;
        table.actions = self.rows.iter().any(|row| row.id != current);
        if shown.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No sessions match your search. Try another device or IP address.",
            )));
        }
        let card = render(Card {
            id: "own-sessions-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "own-sessions-filters",
            vec![ToolbarControl::search(
                "own-sessions-search",
                "search",
                "Search sessions",
                &form["search"],
                "Search by device, IP address or place…",
            )],
        ))?;
        let other_count = self.rows.iter().filter(|row| row.id != current).count();
        let actions = render(Button {
            id: "sign-out-other-sessions",
            event: "request_sign_out_others",
            working: "Opening…",
            variant: ButtonVariant::Danger,
            disabled: other_count == 0,
            body: Html::text("Sign out everywhere else"),
            ..Button::default()
        })?;
        let header = render(Header {
            title: Html::text("My settings"),
            actions,
            ..Header::default()
        })?;
        let dialog = match &self.pending {
            Some(OwnPending::One(session)) => {
                let device = client_name(session.user_agent.as_deref());
                let address = session
                    .ip_address
                    .as_deref()
                    .unwrap_or("an unknown address");
                let consequence = format!("{device} at {address} will be signed out.");
                render(
                    ConfirmDialog {
                        id: "sign-out-session-confirm",
                        consequence: &consequence,
                        detail: "That device will need to sign in again. This cannot be undone.",
                        confirm: "Sign out",
                        working: "Signing out…",
                        confirm_event: "sign_out",
                        cancel_event: "cancel_sign_out",
                    }
                    .destructive(),
                )?
            }
            Some(OwnPending::Others(count)) => {
                let consequence = if *count == 1 {
                    "1 other session will be signed out.".to_owned()
                } else {
                    format!("{count} other sessions will be signed out.")
                };
                render(ConfirmDialog{ id: "sign-out-other-sessions-confirm",
                    consequence: &consequence,
                    detail: "This device stays signed in. Every other device will need to sign in again.",
                    confirm: "Sign out everywhere else",
                    working: "Signing out…",
                    confirm_event: "sign_out_others",
                    cancel_event: "cancel_sign_out",
                }.destructive())?
            }
            None => Html::EMPTY,
        };
        let mut flash = FlashMap::default();
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        OwnView {
            flash: render(FlashGroup {
                id: "own-sessions-flash",
                flash,
            })?,
            header,
            current: SettingsTab::Sessions,
            toolbar,
            card,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for Own {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, OWN_SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Event(value) => {
                    self.event(db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                rows: self.rows.len(),
                ..LiveBody::default()
            })
        })
    }
}

/// The dashboard widget: how many durable sessions exist right now. The count
/// is platform-wide, read again when the dashboard counts a refresh and only
/// while `admin.system.session.list` is effective; otherwise an em dash and no
/// query. Links to the list unless the account is customizing the layout.
struct Panel {
    core: Arc<Core>,
    args: bilibi_dashboard::PanelArgs,
    cache: bilibi_dashboard::PanelCache,
}
impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            if let Some(html) = self.cache.fresh(&self.args) {
                return Ok(LiveBody {
                    html: html.to_owned(),
                    ..LiveBody::default()
                });
            }
            let client = db.get().await?;
            let allowed = effective_capabilities(&**client, request.scope)
                .await?
                .contains(LIST);
            let count = if allowed {
                self.core.sessions.count(&**client).await?.to_string()
            } else {
                "—".into()
            };
            let id = self.args.id();
            let html = StatStrip {
                id: &id,
                title: "Sessions",
                href: if allowed && !self.args.editing {
                    PATH
                } else {
                    ""
                },
                items: vec![
                    StatItem::number("Open", count),
                    StatItem::text("Store", "Durable"),
                    StatItem::text("Scope", "Platform"),
                ],
            }
            .render()
            .map_err(|_| Error::Internal)?;
            Ok(LiveBody {
                html: self.cache.store(html),
                ..LiveBody::default()
            })
        })
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "index" => Some("Sessions"),
            "own" => Some("Your sessions"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let html = match request.operation {
                "index" => {
                    Index::new(self.0.clone(), request.query)?
                        .render(db, scope)
                        .await?
                }
                "own" => {
                    Own::new(self.0.clone(), request.query)?
                        .render(db, scope)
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
                "index" => Box::new(Index::new(self.0.clone(), request.query)?),
                "own" => Box::new(Own::new(self.0.clone(), request.query)?),
                "dashboard-stats" => Box::new(Panel {
                    core: self.0.clone(),
                    args: bilibi_dashboard::PanelArgs::from_request(&request)?,
                    cache: bilibi_dashboard::PanelCache::default(),
                }),
                _ => return Ok(None),
            };
            Ok(Some(state))
        })
    }
}
