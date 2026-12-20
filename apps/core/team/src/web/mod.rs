//! `/teams` and `/teams/{id}`: one list, one record page, one create dialog.
//! Every write goes through the operation contracts (`PageContracts`), the
//! same ones agents and the "Add to team" action reach.
mod dialogs;
mod list;
mod record;
use crate::{LeadAbove, Member, Team, TeamRole, TeamRow, Teams, MANAGE, PAGES};
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::{PageColumns, PageViews};
use bilibi_picklists::PickLists;
use bilibi_records::Records;
use bilibi_tenancy::{PartyProofs, Scope};
use bilibi_ui::{page::*, *};
use bilibi_user::{StaffChoice, UserService};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/team",
    static TEAMS = bilibi_table_columns::TableColumns::new("core_teams")
        .shown(&[("company_id", "company"), ("parent_id", "parent")]);
    static MEMBERS = bilibi_table_columns::TableColumns::new("core_team_members")
        .key(&["team_id", "user_id"])
        .shown(&[("added_at", "added"), ("user_id", "name")])
        .exclude(&[("team_id", "Every row is of the team this page shows")]);
}

/// The drop target of the add-members review (`lib.rs`).
pub(crate) const ADD_TARGET: &str = "team.add_members";
const SIZES: [u64; 3] = [25, 50, 100];
/// How many sub-teams the record page shows before linking to the list.
const SUB_LIMIT: i64 = 25;
static LIST_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: [
            ("name".into(), SortDir::Asc),
            ("kind".into(), SortDir::Asc),
            ("leads".into(), SortDir::Asc),
            ("members".into(), SortDir::Asc),
            ("parent".into(), SortDir::Asc),
            ("company".into(), SortDir::Asc),
        ]
        .into(),
        default_sort: Some("name".into()),
        page_sizes: SIZES.to_vec(),
        filters: [
            ("kind".into(), Filter::string("")),
            ("parent".into(), Filter::string("")),
        ]
        .into(),
        omit_defaults: true,
        omit_blank: vec!["search".into(), "kind".into(), "parent".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("team list spec")
});
static MEMBER_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: SIZES.to_vec(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("team member spec")
});

#[derive(Clone)]
pub(crate) struct Pages {
    pub teams: Arc<Teams>,
    pub users: Arc<UserService>,
    pub picklists: Arc<PickLists>,
    pub parties: Arc<PartyProofs>,
    pub records: Arc<Records>,
    pub contracts: Arc<PageContracts>,
    pub views: Arc<PageViews>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}
impl Pages {
    fn state(&self, r: &PageRequest<'_, Scope>) -> Result<State> {
        let id = match r.operation {
            "record" => Some(
                r.path
                    .get("id")
                    .and_then(|s| s.parse().ok())
                    .filter(|v: &i64| *v > 0)
                    .ok_or(Error::NotFound)?,
            ),
            "list" => None,
            _ => return Err(Error::NotFound),
        };
        let spec = if id.is_some() {
            MEMBER_SPEC.clone()
        } else {
            LIST_SPEC.clone()
        };
        let (table, builtins) = if id.is_some() {
            ("team-members", record::member_columns())
        } else {
            ("teams", list::columns(true))
        };
        Ok(State {
            pages: self.clone(),
            id,
            framed: r.framed,
            list: ListState::parse(r.query, spec).map_err(|_| Error::Invalid)?,
            // columns: MEMBERS, TEAMS
            columns: PageColumns::mount(self.views.clone(), table, builtins)
                .map(|columns| match id {
                    Some(id) => columns.with_database(&MEMBERS).under(&[&id]),
                    None => columns.with_database(&TEAMS),
                })
                .map_err(|_| Error::Internal)?,
            // columns: TEAMS
            sub_columns: PageColumns::mount(
                self.views.clone(),
                "team-subteams",
                list::columns(false),
            )
            .map(|columns| columns.with_database(&TEAMS))
            .map_err(|_| Error::Internal)?,
            rows: Vec::new(),
            total: 0,
            record: None,
            subs: Vec::new(),
            sub_total: 0,
            selection: Selection {
                event: "select".into(),
                noun: "members".into(),
                ..Selection::default()
            },
            page_keys: Vec::new(),
            can_create: false,
            kinds: Vec::new(),
            team_choices: Vec::new(),
            create: None,
            add: None,
            removing: Vec::new(),
            role_add: None,
            role_removing: None,
            flash: None,
            redirect: None,
            commits: CommitStates::default(),
            reload: true,
            initial_query: Some(r.query.clone()),
            drop: r.query.get(bilibi_records::DROP_PARAM).cloned(),
        })
    }
}
impl bilibi_ui::page::Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(if operation == "list" { "Teams" } else { "Team" })
    }
    fn render<'a>(&'a self, r: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = r.scope.ok_or(Error::Unauthorized)?;
            let mut state = self.state(&r)?;
            let body = state
                .update(LiveRequest {
                    db: r.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title: state.record.as_ref().map(|r| r.team.name.clone()),
            })
        })
    }
    fn mount<'a>(&'a self, r: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(Some(
                Box::new(self.state(&r)?) as Box<dyn LiveState<Scope, Error>>
            ))
        })
    }
}

/// What the record page reads about its team.
pub(crate) struct Record {
    team: Team,
    parent_name: Option<String>,
    company_name: Option<String>,
    kind_label: String,
    members: Vec<Member>,
    member_total: u64,
    /// Members whose account is no longer active staff.
    inactive: BTreeSet<i64>,
    leads: Vec<Member>,
    above: Vec<LeadAbove>,
    /// The roles the team gives its members.
    roles: Vec<TeamRole>,
    /// The roles the reader may give it now (the "+ Add role" picker).
    role_choices: Vec<TeamRole>,
    /// The reader may change the team and holds role-update permission.
    can_manage_roles: bool,
    /// The reader may change this team now.
    can_change: bool,
    archived: bool,
    companies: Vec<Choice>,
    /// The team and its sub-teams, never offered as its parent.
    not_parents: BTreeSet<i64>,
    history: bool,
    /// When each member on the page joined, as the reader reads dates.
    added: BTreeMap<i64, bilibi_ui::flex_table::Instant>,
}
/// The staff chosen in a dialog, kept on the server across searches.
#[derive(Default)]
pub(crate) struct Picker {
    selected: Vec<(i64, String)>,
    query: String,
    hits: Vec<StaffChoice>,
}
#[derive(Default)]
pub(crate) struct CreateDraft {
    values: HashMap<String, String>,
    /// The companies the reader works in, offered for the team's company.
    companies: Vec<Choice>,
    leads: Picker,
    errors: BTreeMap<String, Vec<String>>,
}
/// The "Add role" dialog: the role chosen and the refusal, if any.
#[derive(Default)]
pub(crate) struct RoleDraft {
    role: String,
    errors: BTreeMap<String, Vec<String>>,
}
#[derive(Default)]
pub(crate) struct AddDraft {
    /// The team the people join; chosen in the dialog on the list page.
    team: Option<i64>,
    people: Picker,
    errors: BTreeMap<String, Vec<String>>,
}
pub(crate) struct State {
    pages: Pages,
    id: Option<i64>,
    framed: bool,
    /// The teams list's state, or the members table's paging on a record.
    list: ListState,
    columns: PageColumns,
    sub_columns: PageColumns,
    rows: Vec<TeamRow>,
    total: u64,
    record: Option<Record>,
    subs: Vec<TeamRow>,
    sub_total: i64,
    selection: Selection,
    page_keys: Vec<String>,
    can_create: bool,
    kinds: Vec<Choice>,
    team_choices: Vec<(i64, String)>,
    create: Option<CreateDraft>,
    add: Option<AddDraft>,
    /// Members waiting for the remove confirmation.
    removing: Vec<i64>,
    role_add: Option<RoleDraft>,
    /// The role waiting for the take-away confirmation.
    role_removing: Option<i64>,
    flash: Option<(StatusKind, String)>,
    redirect: Option<(String, String)>,
    commits: CommitStates,
    reload: bool,
    initial_query: Option<HashMap<String, String>>,
    /// Staff carried here by "Add to team" (`?drop=`), opened once.
    drop: Option<String>,
}
pub(crate) fn render(t: impl Template) -> Result<Html> {
    Html::render(&t).map_err(|_| Error::Internal)
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
fn form_values(v: &Value, ns: &str) -> Result<HashMap<String, String>> {
    params::form_values_checked(v, ns, params::FIELD_LIMIT).map_err(Error::refused)
}
fn permitted<T>(result: Result<T>) -> Result<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(Error::Forbidden | Error::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}
pub(crate) fn summary(prefix: &str, errors: &BTreeMap<String, Vec<String>>) -> Result<Html> {
    summary_named(prefix, errors, label_of)
}
/// The error summary of a dialog whose fields carry the tenant's words.
pub(crate) fn summary_named(
    prefix: &str,
    errors: &BTreeMap<String, Vec<String>>,
    label: impl Fn(&str) -> String,
) -> Result<Html> {
    let mut summary = ErrorSummary::new(format!("{prefix}-errors"));
    for (field, messages) in errors {
        for message in messages {
            summary.push(
                format!("{prefix}-{}", field.replace('_', "-")),
                error_sentence(&label(field), message),
            );
        }
    }
    render(summary)
}
fn label_of(field: &str) -> String {
    match field {
        "name" => "Label".into(),
        "parent_id" => "Parent team".into(),
        "company_id" => "Company".into(),
        "user_ids" => "People".into(),
        "role_id" => "Role".into(),
        other => {
            let mut s = other.replace('_', " ");
            if let Some(first) = s.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            s
        }
    }
}

impl State {
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        if let Some(query) = self.initial_query.take() {
            self.columns.from_params(db, scope, &query).await?;
        }
        self.columns.refresh_views(db, scope).await?;
        let connection = db.get().await?;
        let client = &**connection;
        let locale = self
            .pages
            .locales
            .resolve(client, scope, None)
            .await?
            .locale;
        let display = self
            .pages
            .display
            .display(client, scope, None, locale)
            .await?;
        let held = bilibi_authz::effective_capabilities(client, scope).await?;
        self.can_create = held.contains(MANAGE);
        self.kinds = self
            .pages
            .picklists
            .choices(client, scope, crate::KINDS, None)
            .await?;
        self.team_choices = self.pages.teams.choices(client, scope).await?;
        let limit = self.list.page_size as i64;
        if let Some(id) = self.id {
            let before: Vec<i64> = self
                .record
                .as_ref()
                .map(|r| r.members.iter().map(|m| m.user_id).collect())
                .unwrap_or_default();
            let record = record::read(
                &self.pages,
                client,
                scope,
                id,
                &mut self.list,
                limit,
                &held,
                &display,
            )
            .await?;
            self.reload |= before != record.members.iter().map(|m| m.user_id).collect::<Vec<_>>()
                || self.record.as_ref().is_none_or(|r| r.team != record.team);
            self.page_keys = record
                .members
                .iter()
                .map(|m| m.user_id.to_string())
                .collect();
            self.record = Some(record);
            let (subs, sub_total) = self
                .pages
                .teams
                .list(
                    client,
                    scope,
                    &crate::TeamQuery {
                        search: "",
                        kind: "",
                        parent: Some(id),
                        sort: "",
                        desc: false,
                        limit: SUB_LIMIT,
                        offset: 0,
                    },
                )
                .await?;
            self.subs = subs;
            self.sub_total = sub_total;
        } else {
            let parent = self.list.filters["parent"].parse::<i64>().ok();
            let query = |offset| crate::TeamQuery {
                search: &self.list.search,
                kind: &self.list.filters["kind"],
                parent,
                sort: self.list.sort_by.as_deref().unwrap_or("name"),
                desc: self.list.sort_dir == Some(SortDir::Desc),
                limit,
                offset,
            };
            let (rows, total) = self
                .pages
                .teams
                .list(client, scope, &query((self.list.page as i64 - 1) * limit))
                .await?;
            let (rows, total) = if self
                .list
                .clamp_to_last_page((total as u64).div_ceil(self.list.page_size), true)
            {
                self.reload = true;
                let offset = (self.list.page as i64 - 1) * limit;
                self.pages
                    .teams
                    .list(
                        client,
                        scope,
                        &crate::TeamQuery {
                            search: &self.list.search,
                            kind: &self.list.filters["kind"],
                            parent,
                            sort: self.list.sort_by.as_deref().unwrap_or("name"),
                            desc: self.list.sort_dir == Some(SortDir::Desc),
                            limit,
                            offset,
                        },
                    )
                    .await?
            } else {
                (rows, total)
            };
            self.reload |= self
                .rows
                .iter()
                .map(|r| (r.team.id, r.team.version, r.members))
                .ne(rows.iter().map(|r| (r.team.id, r.team.version, r.members)));
            self.rows = rows;
            self.total = total as u64;
        }
        db.release();
        if self.reload {
            let keys: Vec<Value> = match &self.record {
                Some(r) => r.members.iter().map(|m| m.user_id.into()).collect(),
                None => self.rows.iter().map(|r| r.team.id.into()).collect(),
            };
            self.columns.load(db, scope, &keys, &display).await?;
            let subs: Vec<Value> = self.subs.iter().map(|r| r.team.id.into()).collect();
            self.sub_columns.load(db, scope, &subs, &display).await?;
            self.reload = false;
        }
        Ok(())
    }
    /// Calls one operation contract; a refusal becomes the page's message
    /// and, for a dialog, its field errors.
    async fn submit(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<std::result::Result<Value, BTreeMap<String, Vec<String>>>> {
        let result = self
            .pages
            .contracts
            .submit(
                db,
                &Call {
                    scope,
                    credential,
                    event,
                    contract,
                    service: PAGES,
                },
                input,
            )
            .await;
        self.reload = true;
        let message = match result {
            Ok(v) => return Ok(Ok(v)),
            Err(bilibi_agent_api::Error::Backend(
                e @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(e),
            Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
                let message = fields
                    .iter()
                    .flat_map(|(k, vs)| vs.iter().map(move |v| error_sentence(&label_of(k), v)))
                    .collect::<Vec<_>>()
                    .join(" ");
                self.flash = Some((StatusKind::Error, message));
                return Ok(Err(fields));
            }
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => "You do not have permission to change this team.".to_owned(),
            Err(
                bilibi_agent_api::Error::NotFound
                | bilibi_agent_api::Error::Backend(Error::NotFound),
            ) => "This team or person no longer exists. Reload the page.".to_owned(),
            Err(bilibi_agent_api::Error::Backend(Error::Conflict | Error::Stale { .. })) => {
                "Someone else changed this team at the same moment. Try again.".to_owned()
            }
            Err(e) => e.to_string(),
        };
        self.flash = Some((StatusKind::Error, message.clone()));
        Ok(Err([("form".to_owned(), vec![message])].into()))
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        v: &Value,
    ) -> Result<()> {
        match text(v, "type") {
            "filters" => {
                self.list
                    .apply_filters(&form_values(v, bilibi_ui::list_state::FILTERS_FORM)?);
                self.selection.clear();
                self.reload = true;
            }
            "page" => {
                self.list.put_page(v["page"].as_str());
                self.reload = true;
            }
            "grid" | "grid_subs" => {
                let query = self.list.to_params();
                let params = PageColumns::event_values(v)?;
                let columns = if text(v, "type") == "grid" {
                    &mut self.columns
                } else {
                    &mut self.sub_columns
                };
                match columns
                    .handle(
                        db,
                        scope,
                        &params,
                        bilibi_grid::ViewCaller {
                            contracts: &self.pages.contracts,
                            credential,
                            service: "core/team.pages",
                            event: text(v, "type"),
                            query,
                        },
                    )
                    .await?
                {
                    bilibi_grid::Outcome::Patch => self.reload = true,
                    bilibi_grid::Outcome::Sort(key) => {
                        if !self.list.next_sort(&key) {
                            return Err(Error::Invalid);
                        }
                        self.reload = true;
                    }
                    bilibi_grid::Outcome::Update | bilibi_grid::Outcome::Noop => {}
                }
            }
            "clear-flash" => self.flash = None,
            "select" => self.selection.apply(
                v["op"].as_str().unwrap_or(""),
                v["key"].as_str(),
                &self.page_keys,
            ),
            bilibi_records::DROP_EVENT => {
                let records = text(v, "records").to_owned();
                self.receive_drop(db, scope, &records).await?;
            }
            event => return self.dialog_event(db, scope, credential, event, v).await,
        }
        Ok(())
    }
    /// Staff dropped on the Teams tile, or carried by "Add to team": the
    /// same add-members review as "+ Add members", with them chosen.
    async fn receive_drop(&mut self, db: &mut Db, scope: &Scope, text: &str) -> Result<()> {
        if !self.can_create {
            self.flash = Some((
                StatusKind::Error,
                "You do not have permission to change teams.".into(),
            ));
            return Ok(());
        }
        match self
            .pages
            .records
            .receive(db, scope, ADD_TARGET, text)
            .await?
        {
            Ok(dropped) => {
                let mut draft = self.add.take().unwrap_or_default();
                draft.team = draft.team.or(self.id);
                for record in dropped {
                    if let (Ok(id), Some(name)) = (record.id.parse::<i64>(), record.label) {
                        if !draft.people.selected.iter().any(|(s, _)| *s == id) {
                            draft.people.selected.push((id, name));
                        }
                    }
                }
                self.add = Some(draft);
                self.flash = None;
                self.search_staff(db, scope, String::new()).await?;
            }
            Err(refusal) => self.flash = Some((StatusKind::Error, refusal.message())),
        }
        Ok(())
    }
    async fn view(&self, db: &Db, scope: &Scope) -> Result<String> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "teams").await?;

        let (header, sections, variant) = match &self.record {
            Some(record) => record::view(self, record, &words)?,
            None => list::view(self)?,
        };
        let mut dialog = Html::EMPTY;
        if let Some(draft) = &self.create {
            dialog.push(&dialogs::create(self, draft, &words)?);
        }
        if let Some(draft) = &self.add {
            dialog.push(&dialogs::add(self, draft)?);
        }
        if !self.removing.is_empty() {
            dialog.push(&dialogs::remove(self)?);
        }
        if let (Some(draft), Some(record)) = (&self.role_add, &self.record) {
            dialog.push(&dialogs::add_role(record, draft)?);
        }
        if let (Some(role), Some(record)) = (self.role_removing, &self.record) {
            dialog.push(&dialogs::remove_role(record, role)?);
        }
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        let id = self.id.map(|id| id.to_string()).unwrap_or_default();
        let html = View {
            header,
            sections,
            dialog,
            flash,
            record_id: &id,
            variant,
        }
        .render()
        .map_err(|_| Error::Internal)?;
        // The list takes dropped staff only while its add action shows.
        let zone = self
            .pages
            .records
            .drop_target(ADD_TARGET)
            .filter(|_| self.can_create && self.id.is_none())
            .map(|target| target.zone());
        Ok(match zone {
            Some(zone) => zone.wrap("teams-drop", Html::raw(html)).to_string(),
            None => html,
        })
    }
}
impl LiveState<Scope, Error> for State {
    fn panels(&self) -> Vec<PanelSpec> {
        match &self.record {
            Some(record) if record.history => vec![PanelSpec {
                id: "team-record-history".into(),
                embed: "audit.record-history".into(),
                path: [
                    ("panel".into(), "team-record-history".into()),
                    ("kinds".into(), "team,team_member,team_role".into()),
                    ("id".into(), record.team.id.to_string()),
                ]
                .into(),
                query: HashMap::new(),
            }],
            _ => Vec::new(),
        }
    }
    fn update<'a>(&'a mut self, r: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            // Refresh permissions before processing a stale page's events.
            self.load(r.db, r.scope).await?;
            match r.input {
                LiveInput::Refresh => {}
                LiveInput::Params(v) => {
                    let spec = if self.id.is_some() {
                        MEMBER_SPEC.clone()
                    } else {
                        LIST_SPEC.clone()
                    };
                    self.list = ListState::parse(v, spec).map_err(|_| Error::Invalid)?;
                    self.initial_query = Some(v.clone());
                    if let Some(drop) = v.get(bilibi_records::DROP_PARAM) {
                        self.drop = Some(drop.clone());
                    }
                    self.reload = true;
                }
                LiveInput::Event(v) => self.event(r.db, r.scope, r.credential, v).await?,
            };
            if let Some(drop) = self.drop.take() {
                self.receive_drop(r.db, r.scope, &drop).await?;
            }
            if let Some((path, message)) = self.redirect.take() {
                return Ok(LiveBody {
                    redirect: Some(path),
                    flash: Some((StatusKind::Success, message)),
                    ..LiveBody::default()
                });
            }
            self.load(r.db, r.scope).await?;
            Ok(LiveBody {
                html: self.view(r.db, r.scope).await?,
                query: {
                    let mut q = self.list.to_params();
                    q.extend(self.columns.params());
                    q
                },
                ..LiveBody::default()
            })
        })
    }
}
#[derive(Template)]
#[template(path = "team_page.html")]
struct View<'a> {
    header: Html,
    sections: Vec<Html>,
    dialog: Html,
    flash: FlashMap<'a>,
    record_id: &'a str,
    variant: PageVariant,
}

fn agent_columns<'a>(
    _client: &'a tokio_postgres::Client,
    _scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        // columns: TEAMS
        PageColumns::mount(views, "teams", list::columns(true))
            .map(|columns| columns.with_database(&TEAMS))
            .map_err(|_| Error::Internal)
    })
}

bilibi_grid::contribute_page_metadata!(
    "core/team",
    "core/team.grid-page",
    "teams",
    None,
    crate::VIEW,
    Some(|| LIST_SPEC.clone()),
    &[],
    None,
    agent_columns
);

fn agent_member_columns<'a>(
    _client: &'a tokio_postgres::Client,
    _scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        // columns: MEMBERS
        PageColumns::mount(views, "team-members", record::member_columns())
            .map(|columns| columns.with_database(&MEMBERS))
            .map_err(|_| Error::Internal)
    })
}
bilibi_grid::contribute_page_metadata!(
    "core/team",
    "core/team.grid-member-page",
    "team-members",
    None,
    crate::VIEW,
    None,
    &[],
    None,
    agent_member_columns
);
