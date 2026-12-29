//! The affiliation panels a Person page and a Company page mount: one list
//! and editor of dated positions with work contacts, discovered as
//! `person.affiliations` and `company.affiliations` embeds. The host resolves
//! its own record and passes its ID; this panel reauthorizes every read and
//! write through the owner and never guesses a company-to-person link.
use crate::{
    contributions::{CREATE, LIST, UNLINK, UPDATE, VIEW},
    Affiliation, AffiliationId, AffiliationInput, AffiliationService, CalendarDate, EffectiveDates,
    OrganisationId, PersonId, Search,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_grid::KeptColumns;
use bilibi_locale::Locales;
use bilibi_module_registry::contributions::{PageWrites, Pending, PAGE_WRITES};
use bilibi_principal_directory::PrincipalDirectory;
use bilibi_tenancy::{PartyProofs, Scope};
use bilibi_ui::{
    list_state::{InvalidPageSize, FILTERS_FORM},
    lists::RecordLink,
    page::*,
    params, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome,
    Combobox, CommitStates, CommitStatus, ConfirmDialog, Field, Filter, FilterToolbar, FlexRow,
    FlexTable, Html, IconButton, IconKind, InlineEdit, InlineField, InputKind, ListColumns,
    ListSpec, ListState, Modal, Pagination, Restricted, RestrictedField, SectionHeading, SortDir,
    TableEmpty, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{btree_map, hash_map, BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

mod labels;

bilibi_table_columns::table_columns! { "core/affiliation",
    static AFFILIATIONS = bilibi_table_columns::TableColumns::new("person_affiliations")
        .viewed_by(&[VIEW, LIST])
        .labels(&[("title", "Role"), ("unlinked_at", "Unlinked")])
        .shown(&[
            // The party column is one or the other, by the page it is on.
            ("organisation_id", "organisation"),
            ("person_id", "person"),
            ("effective_from", "from"),
            ("effective_to", "to"),
        ]);
}

pub const SERVICE: &str = "core/affiliation.pages";
// Every write the panel makes is an Affiliation contract (ADR 01).
inventory::submit! { bilibi_module_registry::Contribution::new(PAGE_WRITES, SERVICE, bilibi_module_registry::Provenance { module: "core/affiliation", source: file!(), line: line!() }, &PageWrites {
    service: SERVICE,
    contracts: &[("add_affiliation", "core.affiliation.create"), ("add_affiliation", "core.affiliation.contact.create"), ("save_field", "core.affiliation.update"), ("end_affiliation", "core.affiliation.end"), ("unlink", "core.affiliation.unlink")],
    pending: Pending::None,
}) }
const SIZES: [u64; 4] = [25, 50, 100, 300];
/// A person box value that names someone to create instead of one to link.
const NEW_PERSON_PREFIX: &str = "new:";
/// The most rows a panel reads before filtering in memory.
const CEILING: usize = 300;
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("party".into(), SortDir::Asc),
            ("title".into(), SortDir::Asc),
            ("from".into(), SortDir::Desc),
            ("to".into(), SortDir::Desc),
            ("status".into(), SortDir::Asc),
        ]),
        default_sort: Some("party".into()),
        page_sizes: SIZES.to_vec(),
        default_page_size: 25,
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([(
            "history".into(),
            Filter::one_of(&["current", "all"], "current"),
        )]),
        omit_blank: vec!["search".into()],
        param_prefix: "affiliations_".into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("affiliation panel list spec")
});

#[derive(Clone)]
pub struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: Arc<bilibi_grid::PageViews>,
    pub affiliations: Arc<AffiliationService>,
    pub persons: Arc<bilibi_person::PersonService>,
    pub contracts: Arc<PageContracts>,
    pub proofs: Arc<PartyProofs>,
    pub directory: Arc<PrincipalDirectory>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
}
impl Pages {
    async fn allowed(&self, db: &Db, scope: &Scope, capability: &str) -> Result<bool> {
        let client = db.get().await?;
        Ok(effective_capabilities(&**client, scope)
            .await?
            .contains(capability))
    }
    async fn display(&self, db: &Db, scope: &Scope) -> Result<DisplayContext> {
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        self.display.display(&**client, scope, None, locale).await
    }
}
impl Page<Scope, Error> for Pages {
    fn title(&self, _operation: &str) -> Option<&'static str> {
        None
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = Panel::new(self.clone(), &request)?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(Some(
                Box::new(Panel::new(self.clone(), &request)?) as Box<dyn LiveState<Scope, Error>>
            ))
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Host {
    Person(PersonId),
    Organisation(OrganisationId),
}
impl Host {
    fn party_column(self) -> (&'static str, &'static str) {
        match self {
            Host::Person(_) => ("organisation", "Organisation"),
            Host::Organisation(_) => ("person", "Contact"),
        }
    }
    fn is_company(self) -> bool {
        matches!(self, Host::Organisation(_))
    }
    fn owns(self, affiliation: &Affiliation) -> bool {
        match self {
            Host::Person(id) => affiliation.affiliation.person_id == id,
            Host::Organisation(id) => affiliation.affiliation.organisation_id == id,
        }
    }
}
/// One listed affiliation with the other party's label resolved once.
struct Entry {
    affiliation: Affiliation,
    party_id: i64,
    party_label: String,
    status: &'static str,
}
impl Entry {
    fn key(&self) -> String {
        self.affiliation.id.get().to_string()
    }
    fn text(&self, column: &str) -> &str {
        let a = &self.affiliation.affiliation;
        match column {
            "title" => a.title.as_deref().unwrap_or(""),
            "work_email" => a.work_email.as_deref().unwrap_or(""),
            "work_phone" => a.work_phone.as_deref().unwrap_or(""),
            "from" => a.dates.from().map(CalendarDate::as_str).unwrap_or(""),
            "to" => a.dates.to().map(CalendarDate::as_str).unwrap_or(""),
            _ => "",
        }
    }
}
struct PendingEnd {
    id: AffiliationId,
    version: i64,
    label: String,
    date: String,
    error: String,
}
/// Who an add form links: an existing person, or a name to create.
enum AddPerson {
    Existing(PersonId),
    New(String),
}
/// What an exact typed name means among the people this viewer may see.
enum ExactPerson {
    None,
    One(PersonId),
    Many(Vec<bilibi_person::Person>),
}
struct AddRequest {
    person: AddPerson,
    organisation_id: OrganisationId,
    title: Option<String>,
    work_email: Option<String>,
    work_phone: Option<String>,
    dates: EffectiveDates,
}
struct PendingUnlink {
    id: AffiliationId,
    version: i64,
    label: String,
}
struct Panel {
    pages: Pages,
    anchor: String,
    host: Host,
    framed: bool,
    list: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    statuses: CommitStates,
    adding: bool,
    form: HashMap<String, String>,
    errors: HashMap<String, String>,
    form_notice: String,
    namesakes: Vec<bilibi_person::Person>,
    pending_end: Option<PendingEnd>,
    pending_unlink: Option<PendingUnlink>,
    notice: Option<(bilibi_ui::StatusKind, String)>,
    forwarding: Option<tokio::task::JoinHandle<()>>,
}
impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(job) = self.forwarding.take() {
            job.abort();
        }
    }
}
fn path_id(values: &HashMap<String, String>, key: &str) -> Result<i64> {
    values
        .get(key)
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid)
}
fn render(template: impl Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}
fn event(event: &Value) -> Result<&str> {
    event
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)
}
fn optional(value: Option<&String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}
fn linkable(person: &bilibi_person::Person) -> bool {
    person.retired_at.is_none() && person.system_key.is_none()
}
/// A name that several listed people carry shows each one's code.
fn contact_choices(people: Vec<bilibi_person::Person>) -> Vec<Choice> {
    let mut names: HashMap<String, usize> = HashMap::new();
    for person in &people {
        *names.entry(person.name.to_lowercase()).or_default() += 1;
    }
    people
        .into_iter()
        .map(|person| {
            let shared = names[&person.name.to_lowercase()] > 1;
            let choice = Choice::new(person.name, person.id.get().to_string());
            if shared {
                choice.detail(person.code)
            } else {
                choice
            }
        })
        .collect()
}
fn parse_date(text: Option<&String>) -> std::result::Result<Option<CalendarDate>, ()> {
    match optional(text) {
        None => Ok(None),
        Some(text) => CalendarDate::try_from(text).map(Some).map_err(|_| ()),
    }
}
#[derive(Template)]
#[template(path = "affiliation_panel.html")]
struct View<'a> {
    anchor: &'a str,
    card: Html,
    dialog: Html,
}
impl Panel {
    fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        let host = match request.operation {
            "person" => Host::Person(
                PersonId::new(path_id(request.path, "id")?).map_err(|_| Error::Invalid)?,
            ),
            "organisation" => Host::Organisation(
                OrganisationId::new(path_id(request.path, "id")?).map_err(|_| Error::Invalid)?,
            ),
            _ => return Err(Error::NotFound),
        };
        let anchor = request.path.get("panel").cloned().ok_or(Error::Invalid)?;
        let (party, party_label) = host.party_column();
        // columns: AFFILIATIONS
        let columns = ListColumns::mount(
            &format!("{anchor}-columns"),
            vec![
                BuiltinColumn::new(party, party_label)
                    .grid_field(format!("person_affiliations.{party}_id"))
                    .sortable("party"),
                BuiltinColumn::new("title", fields::TITLE.label)
                    .grid_field("person_affiliations.title")
                    .sortable("title"),
                BuiltinColumn::new("work_email", fields::get("work_email").label)
                    .grid_field("person_affiliations.work_email"),
                BuiltinColumn::new("work_phone", fields::get("work_phone").label)
                    .grid_field("person_affiliations.work_phone"),
                BuiltinColumn::new("from", "From")
                    .grid_field("person_affiliations.effective_from")
                    .sortable("from"),
                BuiltinColumn::new("to", "To")
                    .grid_field("person_affiliations.effective_to")
                    .sortable("to"),
                BuiltinColumn::new("status", "Status").sortable("status"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-affiliation-panel",
            columns,
            &HashMap::new(),
        );
        Ok(Self {
            pages,
            anchor,
            host,
            framed: request.framed,
            list: ListState::parse(&HashMap::new(), SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            rows_changed: true,
            statuses: CommitStates::default(),
            adding: false,
            form: HashMap::new(),
            errors: HashMap::new(),
            form_notice: String::new(),
            namesakes: Vec::new(),
            pending_end: None,
            pending_unlink: None,
            notice: None,
            forwarding: None,
        })
    }
    fn dom(&self, part: &str) -> String {
        format!("{}-{part}", self.anchor)
    }
    /// The business date of an affiliation with `company`, the day sign-in
    /// judges it on; `None` is the tenant's day.
    async fn today(
        &self,
        db: &Db,
        scope: &Scope,
        company: Option<OrganisationId>,
    ) -> Result<String> {
        let client = db.get().await?;
        Ok(bilibi_datetime::company_today(&**client, scope, company)
            .await?
            .to_string())
    }
    /// Whether the host record accepts new affiliations: a live company that
    /// is not archived, or a current non-system person, judged by the owners.
    async fn host_writable(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        Ok(match self.host {
            Host::Person(id) => match self.pages.proofs.person(&**client, scope, id).await {
                Ok(_) => true,
                Err(Error::NotFound | Error::Forbidden) => false,
                Err(error) => return Err(error),
            },
            Host::Organisation(id) => {
                bilibi_company::may_change_record(&**client, scope, id.get()).await?
                    && bilibi_company::require_writable(&**client, scope, id.get(), false)
                        .await
                        .is_ok()
            }
        })
    }
    /// The host's affiliations through the owner's bounded search: current
    /// ones on each affiliation company's day, or the dated history including
    /// unlinked records.
    async fn load(&self, db: &Db, scope: &Scope) -> Result<Vec<Entry>> {
        let history = self.list.filters.get("history").map(String::as_str) == Some("all");
        let on = match self.host {
            Host::Organisation(id) if !history => Some(
                CalendarDate::try_from(self.today(db, scope, Some(id)).await?)
                    .map_err(|_| Error::Internal)?,
            ),
            _ => None,
        };
        let mut found = Vec::new();
        let mut page = 1;
        loop {
            let query = Search {
                person_id: match self.host {
                    Host::Person(id) => Some(id),
                    Host::Organisation(_) => None,
                },
                organisation_id: match self.host {
                    Host::Organisation(id) => Some(id),
                    Host::Person(_) => None,
                },
                include_unlinked: history,
                on: on.clone(),
                page,
                page_size: 100,
            };
            let result = self.pages.affiliations.search(db, scope, &query).await?;
            let more = result.total > page * 100;
            found.extend(result.entries);
            if !more || found.len() >= CEILING {
                break;
            }
            page += 1;
        }
        found.truncate(CEILING);
        let mut days = HashMap::new();
        for affiliation in &found {
            let company = affiliation.affiliation.organisation_id;
            if let hash_map::Entry::Vacant(day) = days.entry(company) {
                day.insert(self.today(db, scope, Some(company)).await?);
            }
        }
        let labels = self
            .party_labels(db, scope, &found, days.keys().copied())
            .await?;
        Ok(found
            .into_iter()
            .map(|affiliation| {
                let party_id = match self.host {
                    Host::Person(_) => affiliation.affiliation.organisation_id.get(),
                    Host::Organisation(_) => affiliation.affiliation.person_id.get(),
                };
                let dates = &affiliation.affiliation.dates;
                let today = days[&affiliation.affiliation.organisation_id].as_str();
                let status = if affiliation.unlinked_at.is_some() {
                    "unlinked"
                } else if dates.to().is_some_and(|to| to.as_str() < today) {
                    "ended"
                } else if dates.from().is_some_and(|from| from.as_str() > today) {
                    "upcoming"
                } else {
                    "current"
                };
                Entry {
                    party_label: labels.get(&party_id).cloned().unwrap_or_else(|| {
                        match self.host {
                            Host::Person(_) => format!("Company #{party_id}"),
                            Host::Organisation(_) => String::new(),
                        }
                    }),
                    party_id,
                    affiliation,
                    status,
                }
            })
            .filter(|entry| history || entry.status == "current")
            .collect())
    }
    fn arrange(&self, entries: Vec<Entry>) -> Vec<Entry> {
        let search = self.list.search.trim().to_lowercase();
        let mut rows: Vec<Entry> = entries
            .into_iter()
            .filter(|entry| {
                search.is_empty()
                    || [
                        entry.party_label.as_str(),
                        entry.text("title"),
                        entry.text("work_email"),
                        entry.text("work_phone"),
                        entry.status,
                    ]
                    .iter()
                    .any(|value| value.to_lowercase().contains(&search))
            })
            .collect();
        let key = self.list.sort_by.clone().unwrap_or_else(|| "party".into());
        rows.sort_by(|a, b| {
            let order = match key.as_str() {
                "title" => a
                    .text("title")
                    .to_lowercase()
                    .cmp(&b.text("title").to_lowercase()),
                "from" => a.text("from").cmp(b.text("from")),
                "to" => a.text("to").cmp(b.text("to")),
                "status" => a.status.cmp(b.status),
                _ => a
                    .party_label
                    .to_lowercase()
                    .cmp(&b.party_label.to_lowercase()),
            };
            order.then(a.affiliation.id.get().cmp(&b.affiliation.id.get()))
        });
        if self.list.sort_dir == Some(SortDir::Desc) {
            rows.reverse();
        }
        rows
    }
    fn inline(
        &self,
        entry: &Entry,
        column: &str,
        label: &str,
        editable: bool,
        display: &DisplayContext,
    ) -> InlineField {
        let key = entry.key();
        let text = entry.text(column);
        let mut field = InlineField::new(
            self.dom(&format!("{key}-{}", column.replace('_', "-"))),
            column,
            label,
            text,
        )
        .version(entry.affiliation.version)
        .status(self.statuses.get(&format!("{key}-{column}")))
        .allow_empty();
        field.id_value = key;
        if matches!(column, "from" | "to") {
            field = field.input_type("date");
            field.class = "tabular-nums".into();
            if let Ok(date) = text.parse::<jiff::civil::Date>() {
                field = field.display_value(display.render_date(date));
            }
        }
        if !editable {
            field = field.readonly();
        }
        field
    }
    async fn may_create_person(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        bilibi_authz::holds_proof(&**client, scope, bilibi_person::CREATE).await
    }
    async fn add_form(
        &self,
        db: &Db,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
    ) -> Result<Html> {
        let client = db.get().await?;
        let restricted =
            bilibi_authz::restrictions_for(&**client, scope, "person_affiliations").await?;
        // A viewer who may not create a person is never offered that choice.
        let can_create_person = self.may_create_person(db, scope).await?;
        let value = |key: &str| self.form.get(key).cloned().unwrap_or_default();
        let errors = |key: &str, label: &str| {
            self.errors
                .get(key)
                .map(|message| bilibi_ui::error_sentence(label, message))
                .into_iter()
                .collect::<Vec<_>>()
        };
        let mut controls = Vec::new();
        let (party, party_label) = self.host.party_column();
        let options: Vec<Choice> = match self.host {
            Host::Person(_) => {
                match bilibi_company::search(
                    &**client,
                    scope,
                    &bilibi_company::SearchQuery {
                        page_size: CEILING as i64,
                        ..bilibi_company::SearchQuery::default()
                    },
                )
                .await
                {
                    Ok(page) => page
                        .entries
                        .into_iter()
                        .filter(|entry| !entry.company.archived())
                        .map(|entry| {
                            Choice::new(entry.company.display_name(), entry.company.id.to_string())
                        })
                        .collect(),
                    Err(Error::Forbidden) => Vec::new(),
                    Err(error) => return Err(error),
                }
            }
            Host::Organisation(_) => {
                match bilibi_person::search_persons(
                    &**client,
                    scope,
                    &bilibi_person::Search {
                        page_size: CEILING as i64,
                        ..bilibi_person::Search::default()
                    },
                )
                .await
                {
                    Ok(page) => {
                        let mut people = self.namesakes.clone();
                        people.extend(page.entries.into_iter().filter(|person| {
                            linkable(person) && !self.namesakes.iter().any(|n| n.id == person.id)
                        }));
                        contact_choices(people)
                    }
                    Err(Error::Forbidden) => Vec::new(),
                    Err(error) => return Err(error),
                }
            }
        };
        let mut combo = Combobox::new(
            self.dom(&format!("add-{party}")),
            format!("affiliation[{party}_id]"),
        )
        .label(party_label)
        .grid_field(format!("person_affiliations.{party}_id"))
        .value(value(&format!("{party}_id")))
        .options(options)
        .placeholder(match self.host {
            Host::Person(_) => "Choose an organisation…",
            Host::Organisation(_) if can_create_person => "Search a contact or type a new name…",
            Host::Organisation(_) => "Search a contact…",
        })
        .errors(errors(&format!("{party}_id"), party_label));
        if self.host.is_company() && can_create_person {
            combo = combo.create(NEW_PERSON_PREFIX, "Create contact");
        }
        controls.push(render(combo)?);
        for (key, label, kind) in [
            ("title", words.get(&fields::TITLE), InputKind::Text),
            (
                "work_email",
                words.get(&fields::WORK_EMAIL),
                InputKind::Email,
            ),
            ("work_phone", words.get(&fields::WORK_PHONE), InputKind::Tel),
            ("effective_from", "From", InputKind::Date),
            ("effective_to", "To", InputKind::Date),
        ] {
            let id = self.dom(&format!("add-{}", key.replace('_', "-")));
            let grid = format!("person_affiliations.{key}");
            if restricted.contains(key) {
                controls.push(render(RestrictedField::new(id, label).grid_field(grid))?);
                continue;
            }
            let mut field = Field::in_form("affiliation", key)
                .id(id)
                .label(label)
                .grid_field(grid)
                .kind(kind)
                .value(value(key))
                .errors(errors(key, label));
            if key == "effective_from" {
                // The one date format of every page ("8 Dec 2026"), not ISO.
                let company = match self.host {
                    Host::Organisation(id) => Some(id),
                    Host::Person(_) => self
                        .form
                        .get("organisation_id")
                        .and_then(|id| id.parse().ok())
                        .and_then(|id| OrganisationId::new(id).ok()),
                };
                let today = self.today(db, scope, company).await?;
                let today = match today.parse::<jiff::civil::Date>() {
                    Ok(date) => self.pages.display(db, scope).await?.render_date(date),
                    Err(_) => today,
                };
                field = field.hint(format!("Start day of this affiliation (today is {today})."));
            }
            controls.push(render(field)?);
        }
        let mut body = Html::EMPTY;
        if !self.form_notice.is_empty() {
            body.push(&render(bilibi_ui::Alert {
                id: &self.dom("add-notice"),
                kind: bilibi_ui::StatusKind::Error,
                class: "mb-2",
                body: Html::text(&self.form_notice),
            })?);
        }
        for control in controls {
            body.push(&control);
        }
        let mut actions = render(Button {
            id: &self.dom("add-cancel"),
            button_type: "button",
            event: "cancel_add",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: &self.dom("add-submit"),
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Adding…",
            body: Html::text(if self.host.is_company() {
                "Add contact"
            } else {
                "Add affiliation"
            }),
            ..Button::default()
        })?);
        render(Modal {
            id: &self.dom("add-modal"),
            title: if self.host.is_company() {
                "Add contact"
            } else {
                "Add affiliation"
            },
            cancel_event: "cancel_add",
            body: render(bilibi_ui::Form {
                id: &self.dom("add"),
                event: "add_affiliation",
                body,
                actions,
                ..bilibi_ui::Form::default()
            })?,
            ..Modal::default()
        })
    }
    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "person_affiliations").await?;

        let client = db.get().await?;
        bilibi_authz::authorize_key(&**client, scope, VIEW).await?;
        let display = self.pages.display(db, scope).await?;
        let editable = self.pages.allowed(db, scope, UPDATE).await?;
        let can_unlink = self.pages.allowed(db, scope, UNLINK).await?;
        let can_create =
            self.pages.allowed(db, scope, CREATE).await? && self.host_writable(db, scope).await?;
        if !can_create {
            self.adding = false;
        }
        if !editable {
            self.statuses.clear_saved();
        }
        self.list.search = self.list.search.trim().chars().take(200).collect();
        let entries = self.arrange(self.load(db, scope).await?);
        let total = entries.len() as u64;
        let total_pages = total.div_ceil(self.list.page_size);
        self.list.clamp_to_last_page(total_pages, true);
        let page = self.list.paginate(&entries);
        // A contact at a company the reader may not change has no controls.
        let mut changeable = BTreeMap::new();
        for entry in page.entries {
            let company = entry.affiliation.affiliation.organisation_id.get();
            if let btree_map::Entry::Vacant(slot) = changeable.entry(company) {
                let may = bilibi_company::may_change_record(&**client, scope, company).await?;
                slot.insert(may);
            }
        }
        let counts = page.counts;
        if self.rows_changed {
            self.columns.load(page.entries, Entry::key);
        }
        self.rows_changed = true;
        let (party, _) = self.host.party_column();
        let mut rows = Vec::with_capacity(page.entries.len());
        for entry in page.entries {
            let key = entry.key();
            let linked = entry.affiliation.unlinked_at.is_none()
                && changeable[&entry.affiliation.affiliation.organisation_id.get()];
            let (kind, href) = match self.host {
                Host::Person(_) => ("core/company", format!("/companies/{}", entry.party_id)),
                Host::Organisation(_) => ("core/person", format!("/contacts/{}", entry.party_id)),
            };
            let mut row = FlexRow::new(key.clone()).slot(
                party,
                render(RecordLink {
                    workspace: self.framed,
                    kind,
                    record_id: &entry.party_id.to_string(),
                    href: &href,
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(&entry.party_label),
                })?,
            );
            for (column, label) in [
                ("title", words.get(&fields::TITLE)),
                ("work_email", words.get(&fields::get("work_email"))),
                ("work_phone", words.get(&fields::get("work_phone"))),
                ("from", words.get(&fields::get("effective_from"))),
                ("to", words.get(&fields::get("effective_to"))),
            ] {
                let value = if entry.affiliation.masked.iter().any(|m| m == column) {
                    // A partial value is read-only: it is not the stored value.
                    render(InlineEdit {
                        field: self.inline(entry, column, label, false, &display),
                    })?
                } else if entry.affiliation.restricted.iter().any(|r| r == column) {
                    render(Restricted::new(self.dom(&format!(
                        "{key}-{}-restricted",
                        column.replace('_', "-")
                    ))))?
                } else {
                    render(InlineEdit {
                        field: self.inline(entry, column, label, editable && linked, &display),
                    })?
                };
                row = row.slot(column, value);
            }
            row = row.slot(
                "status",
                render(Badge::status(
                    if entry.status == "current" {
                        BadgeKind::Success
                    } else {
                        BadgeKind::Neutral
                    },
                    entry.status,
                ))?,
            );
            let mut actions = Html::EMPTY;
            if linked && editable && entry.affiliation.affiliation.dates.to().is_none() {
                actions.push(&render(IconButton {
                    id: &self.dom(&format!("{key}-end")),
                    event: "request_end",
                    name: "key",
                    value: &key,
                    ..IconButton::new("stop", &format!("End {}", entry.party_label))
                })?);
            }
            if linked && can_unlink {
                actions.push(&render(IconButton {
                    id: &self.dom(&format!("{key}-unlink")),
                    kind: IconKind::Danger,
                    event: "request_unlink",
                    name: "key",
                    value: &key,
                    ..IconButton::new("unlink", &format!("Unlink {}", entry.party_label))
                })?);
            }
            row.dom_id = Some(self.dom(&format!("row-{key}")));
            row.actions = actions;
            rows.push(row);
        }
        let table_id = self.dom("table");
        let pagination_id = self.dom("pagination");
        let mut pagination = Pagination::new(&pagination_id, counts, &SIZES);
        pagination.target = &self.anchor;
        AFFILIATIONS
            .load(
                db,
                scope,
                &mut self.columns,
                page.entries.iter().map(Entry::key),
            )
            .await?;
        let mut table = FlexTable::new(&table_id, self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(pagination);
        self.columns.apply_to(&mut table);
        table.target = &self.anchor;
        table.caption = if self.host.is_company() {
            "Contacts"
        } else {
            "Affiliations"
        };
        table.framed = false;
        table.actions = editable || can_unlink;
        if counts.total_entries == 0 {
            let searched = !self.list.search.is_empty();
            table.empty = Some(TableEmpty::Content(Html::text(
                match (self.host, searched) {
                    (Host::Person(_), true) => "No affiliations match your search.",
                    (Host::Person(_), false) => "No affiliations yet.",
                    (Host::Organisation(_), true) => "No contacts match your search.",
                    (Host::Organisation(_), false) => "No contacts yet.",
                },
            )));
        }
        let mut actions = Html::EMPTY;
        if can_create {
            actions.push(&render(Button {
                id: &self.dom("add-toggle"),
                event: "toggle_add",
                button_type: "button",
                variant: ButtonVariant::Primary,
                body: Html::text(if self.host.is_company() {
                    "Add contact"
                } else {
                    "Add affiliation"
                }),
                ..Button::default()
            })?);
        }
        let mut body = render(SectionHeading {
            id: &self.dom("heading"),
            title: if self.host.is_company() {
                "Contacts"
            } else {
                "Affiliations"
            },
            count: Some(total as usize),
            description: match self.host {
                Host::Organisation(_) => {
                    "People at this company you deal with, with their phone and email."
                }
                Host::Person(_) => {
                    "Companies linked to this person and their work contact details."
                }
            },
            actions,
            ..SectionHeading::default()
        })?;
        let form = self.list.filters_form();
        let filters_id = self.dom("filters");
        let mut toolbar = FilterToolbar::new(
            &filters_id,
            vec![
                ToolbarControl::search(
                    &self.dom("search"),
                    "search",
                    if self.host.is_company() {
                        "Search contacts"
                    } else {
                        "Search affiliations"
                    },
                    &form["search"],
                    "Search by name, title, work email or phone…",
                ),
                ToolbarControl::select(
                    &self.dom("history"),
                    "history",
                    "History",
                    &form["history"],
                    bilibi_ui::choices(&[
                        (
                            if self.host.is_company() {
                                "Current contacts"
                            } else {
                                "Current affiliations"
                            },
                            "current",
                        ),
                        ("All dated history", "all"),
                    ]),
                ),
            ],
        );
        toolbar.target = &self.anchor;
        body.push(&render(toolbar)?);
        body.push(&render(table)?);
        let card = render(Card {
            id: &self.dom("card"),
            role: "region",
            labelledby: &self.dom("heading"),
            body,
            ..Card::default()
        })?;
        let dialog = if self.adding && can_create {
            self.add_form(db, scope, &words).await?
        } else if let Some(pending) = &self.pending_unlink {
            render(ConfirmDialog{ id: &self.dom("unlink-confirm"),
                consequence: &format!("The affiliation with {} will be unlinked.", pending.label),
                detail: "The record and its history are kept, but it cannot be edited or used as a current link.",
                confirm: "Unlink",
                working: "Unlinking…",
                confirm_event: "unlink",
                cancel_event: "cancel_unlink",
            })?
        } else if let Some(pending) = &self.pending_end {
            let mut date = Field::in_form("end", "effective_to")
                .grid_field("person_affiliations.effective_to")
                .id(self.dom("end-date"))
                .label("Last day")
                .kind(InputKind::Date)
                .value(&pending.date)
                .hint("End day of this affiliation while keeping history.")
                .required()
                .errors(
                    pending
                        .error
                        .is_empty()
                        .then(Vec::new)
                        .unwrap_or_else(|| vec![pending.error.clone()]),
                );
            date.attrs.autofocus = true;
            let mut actions = render(Button {
                id: &self.dom("end-cancel"),
                button_type: "button",
                event: "cancel_end",
                body: Html::text("Cancel"),
                ..Button::default()
            })?;
            actions.push(&render(Button {
                id: &self.dom("end-confirm"),
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Ending…",
                body: Html::text("End affiliation"),
                ..Button::default()
            })?);
            render(Modal {
                id: &self.dom("end-modal"),
                title: &format!("End the affiliation with {}", pending.label),
                cancel_event: "cancel_end",
                body: render(bilibi_ui::Form {
                    id: &self.dom("end-form"),
                    event: "end_affiliation",
                    body: render(date)?,
                    actions,
                    ..bilibi_ui::Form::default()
                })?,
                ..Modal::default()
            })?
        } else {
            Html::EMPTY
        };
        Ok(LiveBody {
            html: render(View {
                anchor: &self.anchor,
                card,
                dialog,
            })?
            .to_string(),
            query: self.list.to_params(),
            notice: self.notice.take(),
            rows: counts.total_entries as usize,
            ..LiveBody::default()
        })
    }
    /// A row event names an affiliation; it must belong to this host.
    async fn owned(&self, db: &Db, scope: &Scope, key: &str) -> Result<Affiliation> {
        let id = key
            .parse::<i64>()
            .ok()
            .and_then(|id| AffiliationId::new(id).ok())
            .ok_or(Error::Invalid)?;
        let affiliation = self.pages.affiliations.read(db, scope, id).await?;
        if !self.host.owns(&affiliation) {
            return Err(Error::Invalid);
        }
        Ok(affiliation)
    }
    /// The one person an exact typed name already means, when it is not
    /// ambiguous. A viewer who may not list people gets `None`: linking a
    /// person they cannot see would tell them that person exists.
    async fn exact_person(&self, db: &Db, scope: &Scope, name: &str) -> Result<ExactPerson> {
        let client = db.get().await?;
        let query = bilibi_person::DuplicateQuery {
            name: Some(name.to_owned()),
            limit: 100,
            ..bilibi_person::DuplicateQuery::default()
        };
        let mut found = match self
            .pages
            .persons
            .duplicates_on(&**client, scope, &query)
            .await
        {
            Ok(found) => found,
            // The create contract words the refusal of an unacceptable name.
            Err(Error::Forbidden | Error::Invalid) => Vec::new(),
            Err(error) => return Err(error),
        };
        found.retain(linkable);
        Ok(match found.as_slice() {
            [] => ExactPerson::None,
            [person] => ExactPerson::One(person.id),
            _ => ExactPerson::Many(found),
        })
    }
    fn add_input(
        &mut self,
        posted: &HashMap<String, String>,
        can_create_person: bool,
    ) -> Option<AddRequest> {
        self.form = posted.clone();
        self.errors.clear();
        self.form_notice.clear();
        let (party, _) = self.host.party_column();
        let party_key = format!("{party}_id");
        let chosen = optional(posted.get(&party_key));
        let (person, organisation_id) = match self.host {
            Host::Person(person) => (
                Some(AddPerson::Existing(person)),
                chosen
                    .and_then(|id| id.parse::<i64>().ok())
                    .and_then(|id| OrganisationId::new(id).ok()),
            ),
            Host::Organisation(organisation) => (
                chosen.and_then(|value| {
                    if let Some(name) = value.strip_prefix(NEW_PERSON_PREFIX) {
                        let name = name.trim();
                        (!name.is_empty()).then(|| AddPerson::New(name.to_owned()))
                    } else {
                        value
                            .parse::<i64>()
                            .ok()
                            .and_then(|id| PersonId::new(id).ok())
                            .map(AddPerson::Existing)
                    }
                }),
                Some(organisation),
            ),
        };
        if person.is_none() || organisation_id.is_none() {
            let message = match self.host {
                Host::Person(_) => "Choose an organisation.",
                Host::Organisation(_) if can_create_person => {
                    "Choose a contact or type a new name."
                }
                Host::Organisation(_) => "Choose a contact.",
            };
            self.errors.insert(party_key, message.into());
        }
        let from = parse_date(posted.get("effective_from"));
        let to = parse_date(posted.get("effective_to"));
        if from.is_err() {
            self.errors
                .insert("effective_from".into(), "must be a YYYY-MM-DD date".into());
        }
        if to.is_err() {
            self.errors
                .insert("effective_to".into(), "must be a YYYY-MM-DD date".into());
        }
        let dates = match (from, to) {
            (Ok(from), Ok(to)) => match EffectiveDates::new(from, to) {
                Ok(dates) => Some(dates),
                Err(_) => {
                    self.errors.insert(
                        "effective_to".into(),
                        "must be on or after the from date".into(),
                    );
                    None
                }
            },
            _ => None,
        };
        if optional(posted.get("title")).is_some_and(|t| t.chars().count() > 160) {
            self.errors
                .insert("title".into(), "must be at most 160 characters".into());
        }
        let work_email = optional(posted.get("work_email"));
        let work_phone = optional(posted.get("work_phone"));
        if let Err(field_errors) = bilibi_person::validate_person_keeping(
            &bilibi_person::PersonInput {
                name: match &person {
                    Some(AddPerson::New(name)) => name.clone(),
                    _ => "Affiliation".into(),
                },
                kind: bilibi_person::PersonKind::Human,
                email: work_email.clone(),
                phone: work_phone.clone(),
            },
            None,
        ) {
            for error in field_errors {
                let key = match error.field {
                    "email" => "work_email",
                    "phone" => "work_phone",
                    "name" => "person_id",
                    other => other,
                };
                self.errors
                    .entry(key.into())
                    .or_insert_with(|| error.message.into());
            }
        }
        if !self.errors.is_empty() {
            return None;
        }
        Some(AddRequest {
            person: person?,
            organisation_id: organisation_id?,
            title: optional(posted.get("title")),
            work_email,
            work_phone,
            dates: dates?,
        })
    }
    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("");
        let call = |event: &'static str, contract: &'static str| Call {
            scope,
            credential,
            service: SERVICE,
            event,
            contract,
        };
        match event(value)? {
            "filters" => self.list.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self
                .list
                .put_page(value.get("page").and_then(Value::as_str)),
            "sort" => {
                self.list.next_sort(get("sort"));
            }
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
                ColumnsOutcome::Sort(column) => {
                    self.list.next_sort(&column);
                }
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "toggle_add" | "cancel_add" => {
                self.adding = event(value)? == "toggle_add" && !self.adding;
                self.form.clear();
                self.errors.clear();
                self.form_notice.clear();
                self.namesakes.clear();
            }
            "add_affiliation" => {
                if !self.adding {
                    return Err(Error::Invalid);
                }
                let posted = params::form_values_checked(value, "affiliation", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let can_create_person = self.may_create_person(db, scope).await?;
                if let Some(input) = self.add_input(&posted, can_create_person) {
                    let company = self.host.is_company();
                    let person = match &input.person {
                        AddPerson::Existing(id) => AddPerson::Existing(*id),
                        AddPerson::New(name) => match self.exact_person(db, scope, name).await? {
                            ExactPerson::One(id) => AddPerson::Existing(id),
                            ExactPerson::Many(namesakes) => {
                                self.namesakes = namesakes;
                                self.form.remove("person_id");
                                self.errors.insert(
                                    "person_id".into(),
                                    "Several contacts have this name. Choose one from the list."
                                        .into(),
                                );
                                return Ok(());
                            }
                            ExactPerson::None => AddPerson::New(name.clone()),
                        },
                    };
                    let (page_event, contract, facts) = match &person {
                        AddPerson::Existing(person_id) => {
                            let affiliation = AffiliationInput {
                                person_id: *person_id,
                                organisation_id: input.organisation_id,
                                title: input.title.clone(),
                                work_email: input.work_email.clone(),
                                work_phone: input.work_phone.clone(),
                                dates: input.dates.clone(),
                            };
                            let mut facts = facts_json(&affiliation);
                            facts.insert("person_id".into(), json!(person_id.get()));
                            facts.insert(
                                "organisation_id".into(),
                                json!(input.organisation_id.get()),
                            );
                            ("add_affiliation", "core.affiliation.create", facts)
                        }
                        AddPerson::New(name) => {
                            let mut facts = json!({
                                "name": name,
                                "organisation_id": input.organisation_id.get(),
                            })
                            .as_object()
                            .cloned()
                            .unwrap_or_default();
                            for (key, value) in [
                                ("title", &input.title),
                                ("work_email", &input.work_email),
                                ("work_phone", &input.work_phone),
                            ] {
                                if let Some(value) = value {
                                    facts.insert(key.into(), json!(value));
                                }
                            }
                            if let Some(from) = input.dates.from() {
                                facts.insert("effective_from".into(), json!(from.as_str()));
                            }
                            if let Some(to) = input.dates.to() {
                                facts.insert("effective_to".into(), json!(to.as_str()));
                            }
                            ("add_affiliation", "core.affiliation.contact.create", facts)
                        }
                    };
                    let result = self
                        .pages
                        .contracts
                        .submit(db, &call(page_event, contract), Value::Object(facts))
                        .await;
                    match result {
                        Ok(_) => {
                            self.adding = false;
                            self.form.clear();
                            self.notice = Some((
                                bilibi_ui::StatusKind::Success,
                                if company {
                                    "Contact added.".into()
                                } else {
                                    "Affiliation added.".into()
                                },
                            ));
                        }
                        Err(ContractError::Backend(
                            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                        )) => return Err(error),
                        Err(ContractError::InvalidInput(fields)) => {
                            let mut mapped = false;
                            for (field, messages) in fields {
                                let key = match field.as_str() {
                                    "name" | "person_id" => "person_id",
                                    "organisation_id" => "organisation_id",
                                    "title" => "title",
                                    "work_email" | "email" => "work_email",
                                    "work_phone" | "phone" => "work_phone",
                                    "effective_from" => "effective_from",
                                    "effective_to" => "effective_to",
                                    _ => continue,
                                };
                                if let Some(message) = messages.into_iter().next() {
                                    self.errors.entry(key.into()).or_insert(message);
                                    mapped = true;
                                }
                            }
                            if !mapped {
                                self.form_notice = if company {
                                    "The name, title, work contacts or dates are not accepted. Check the values and try again.".into()
                                } else {
                                    "The title, work contacts or dates are not accepted. Check the values and try again.".into()
                                };
                            }
                        }
                        Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
                            let (party, label) = self.host.party_column();
                            self.errors.insert(
                                format!("{party}_id"),
                                format!("is not a live {} of this workspace", label.to_lowercase()),
                            );
                        }
                        Err(
                            ContractError::Forbidden | ContractError::Backend(Error::Forbidden),
                        ) => {
                            let client = db.get().await?;
                            let id = input.organisation_id.get();
                            self.form_notice = if !bilibi_company::may_change_record(
                                &**client, scope, id,
                            )
                            .await?
                            {
                                bilibi_company::record_refusal(&**client, scope, id)
                                    .await?
                                    .into()
                            } else if company {
                                "The contact was not added: you may not add it, a work contact is hidden from you, or the company or contact refuses new links.".into()
                            } else {
                                "The affiliation was not added: you may not add it, a work contact is hidden from you, or the company or person refuses new links.".into()
                            }
                        }
                        Err(_) => {
                            self.form_notice = if company {
                                "The contact was not added. Try again.".into()
                            } else {
                                "The affiliation was not added. Try again.".into()
                            }
                        }
                    }
                }
            }
            "save_field" => {
                let field = get("field");
                if !["title", "work_email", "work_phone", "from", "to"].contains(&field) {
                    return Err(Error::Invalid);
                }
                let submitted = get("value");
                let version: i64 = get("version").parse().map_err(|_| Error::Invalid)?;
                let current = self.owned(db, scope, get("id")).await?;
                let status_key = format!("{}-{field}", current.id.get());
                // Never carry a hidden work contact into a replacement input:
                // a masked one holds only its partial value. Left out, the
                // owner keeps the stored value.
                let mut input = current.affiliation.clone();
                let masked = |key: &str| current.masked.iter().any(|m| m == key);
                if masked("work_email") {
                    input.work_email = None;
                }
                if masked("work_phone") {
                    input.work_phone = None;
                }
                let field_label = match field {
                    "title" => "Title",
                    "work_email" => "Work email",
                    "work_phone" => "Work phone",
                    "from" => "From",
                    "to" => "To",
                    _ => field,
                };
                let text = Some(submitted.to_owned()).filter(|v| !v.trim().is_empty());
                let shaped = match field {
                    "title" => {
                        if text.as_ref().is_some_and(|t| t.chars().count() > 160) {
                            Err("must be at most 160 characters")
                        } else {
                            input.title = text;
                            Ok(())
                        }
                    }
                    "work_email" => {
                        if let Err(errors) = bilibi_person::validate_person_keeping(
                            &bilibi_person::PersonInput {
                                name: "Affiliation".into(),
                                kind: bilibi_person::PersonKind::Human,
                                email: text.clone(),
                                phone: None,
                            },
                            None,
                        ) {
                            Err(errors
                                .into_iter()
                                .next()
                                .map(|e| e.message)
                                .unwrap_or("is not valid"))
                        } else {
                            input.work_email = text;
                            Ok(())
                        }
                    }
                    "work_phone" => {
                        if let Err(errors) = bilibi_person::validate_person_keeping(
                            &bilibi_person::PersonInput {
                                name: "Affiliation".into(),
                                kind: bilibi_person::PersonKind::Human,
                                email: None,
                                phone: text.clone(),
                            },
                            current.affiliation.work_phone.as_deref(),
                        ) {
                            Err(errors
                                .into_iter()
                                .next()
                                .map(|e| e.message)
                                .unwrap_or("is not valid"))
                        } else {
                            input.work_phone = text;
                            Ok(())
                        }
                    }
                    "from" | "to" => match parse_date(Some(&submitted.to_owned())) {
                        Ok(date) => {
                            let (from, to) = if field == "from" {
                                (date, input.dates.to().cloned())
                            } else {
                                (input.dates.from().cloned(), date)
                            };
                            match EffectiveDates::new(from, to) {
                                Ok(dates) => {
                                    input.dates = dates;
                                    Ok(())
                                }
                                Err(_) => Err("must keep the from date on or before the to date"),
                            }
                        }
                        Err(()) => Err("must be a YYYY-MM-DD calendar date"),
                    },
                    _ => unreachable!(),
                };
                let status = match shaped {
                    Err(reason) => CommitStatus::refusal(field_label, submitted, &[reason]),
                    Ok(()) => {
                        let mut facts = facts_json(&input);
                        facts.insert("affiliation_id".into(), json!(current.id.get()));
                        facts.insert("version".into(), json!(version));
                        let result = self
                            .pages
                            .contracts
                            .submit(
                                db,
                                &call("save_field", "core.affiliation.update"),
                                Value::Object(facts),
                            )
                            .await;
                        let masked = self
                            .pages
                            .affiliations
                            .read(db, scope, current.id)
                            .await?
                            .restricted
                            .iter()
                            .any(|r| r == field);
                        let echoed = if masked { "" } else { submitted };
                        match result {
                            Ok(_) => CommitStatus::Saved,
                            Err(ContractError::Backend(
                                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                            )) => return Err(error),
                            Err(
                                ContractError::Forbidden | ContractError::Backend(Error::Forbidden),
                            ) => {
                                let message = bilibi_ui::forbidden("edit this affiliation");
                                self.notice = Some((bilibi_ui::StatusKind::Error, message.clone()));
                                self.statuses.clear_saved();
                                CommitStatus::Error(message)
                            }
                            Err(error)
                                if !changed(&error)
                                    && matches!(error, ContractError::InvalidInput(_)) =>
                            {
                                CommitStatus::refusal(
                                    field_label,
                                    echoed,
                                    &["is not in the accepted shape"],
                                )
                            }
                            Err(error) if changed(&error) => {
                                CommitStatus::Error(bilibi_ui::stale_record().into())
                            }
                            Err(_) => CommitStatus::failure(),
                        }
                    }
                };
                self.statuses.clear();
                self.statuses.put(status_key, status);
            }
            "request_end" => {
                if self.pages.allowed(db, scope, UPDATE).await? {
                    let current = self.owned(db, scope, get("key")).await?;
                    if current.unlinked_at.is_none() {
                        let entries = self.load(db, scope).await?;
                        let label = entries
                            .iter()
                            .find(|e| e.affiliation.id == current.id)
                            .map(|e| e.party_label.clone())
                            .unwrap_or_default();
                        let company = current.affiliation.organisation_id;
                        self.pending_end = Some(PendingEnd {
                            id: current.id,
                            version: current.version,
                            label,
                            date: self.today(db, scope, Some(company)).await?,
                            error: String::new(),
                        });
                    }
                } else {
                    self.notice = Some((
                        bilibi_ui::StatusKind::Error,
                        bilibi_ui::forbidden("end this affiliation"),
                    ));
                }
            }
            "cancel_end" => self.pending_end = None,
            "end_affiliation" => {
                let Some(pending) = self.pending_end.as_mut() else {
                    return Err(Error::Invalid);
                };
                let posted = params::form_values_checked(value, "end", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                pending.date = posted.get("effective_to").cloned().unwrap_or_default();
                let Some(on) = parse_date(Some(&pending.date)).ok().flatten() else {
                    pending.error = "must be a YYYY-MM-DD date".into();
                    return Ok(());
                };
                let input = json!({"affiliation_id": pending.id.get(), "version": pending.version, "effective_to": on.as_str()});
                match self
                    .pages
                    .contracts
                    .submit(db, &call("end_affiliation", "core.affiliation.end"), input)
                    .await
                {
                    Ok(_) => {
                        self.pending_end = None;
                        self.statuses.clear();
                        self.notice = Some((
                            bilibi_ui::StatusKind::Success,
                            "Affiliation ended. The dated record is kept.".into(),
                        ));
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    Err(error) if changed(&error) => {
                        pending.error = bilibi_ui::stale_record().into()
                    }
                    Err(ContractError::InvalidInput(_)) => {
                        pending.error = "must be on or after the from date".into()
                    }
                    Err(_) => {
                        pending.error =
                            "The affiliation was not ended. Review your permission and try again."
                                .into()
                    }
                }
            }
            "request_unlink" => {
                if self.pages.allowed(db, scope, UNLINK).await? {
                    let current = self.owned(db, scope, get("key")).await?;
                    if current.unlinked_at.is_none() {
                        let entries = self.load(db, scope).await?;
                        let label = entries
                            .iter()
                            .find(|e| e.affiliation.id == current.id)
                            .map(|e| e.party_label.clone())
                            .unwrap_or_default();
                        self.pending_unlink = Some(PendingUnlink {
                            id: current.id,
                            version: current.version,
                            label,
                        });
                    }
                } else {
                    self.notice = Some((
                        bilibi_ui::StatusKind::Error,
                        bilibi_ui::forbidden("unlink this affiliation"),
                    ));
                }
            }
            "cancel_unlink" => self.pending_unlink = None,
            "unlink" => {
                if let Some(pending) = self.pending_unlink.take() {
                    let input =
                        json!({"affiliation_id": pending.id.get(), "version": pending.version});
                    self.notice = Some(match self
                        .pages
                        .contracts
                        .submit(db, &call("unlink", "core.affiliation.unlink"), input)
                        .await
                    {
                        Ok(_) => {
                            self.statuses.clear();
                            (
                                bilibi_ui::StatusKind::Success,
                                "Affiliation unlinked. The dated record is kept.".into(),
                            )
                        }
                        Err(ContractError::Backend(error @ (Error::Unauthorized | Error::StepUpRequired { .. }))) => return Err(error),
                        Err(error) if changed(&error) => (
                            bilibi_ui::StatusKind::Error,
                            bilibi_ui::stale_record().into(),
                        ),
                        Err(_) => (
                            bilibi_ui::StatusKind::Error,
                            "The affiliation was not unlinked. Review your permission and reload before trying again.".into(),
                        ),
                    });
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}
impl LiveState<Scope, Error> for Panel {
    fn query_prefix(&self) -> &str {
        &self.list.spec().param_prefix
    }
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                }
                LiveInput::Event(value) => {
                    self.handle(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            self.view(request.db, request.scope).await
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let mut source = self.pages.affiliations.subscribe();
        let (sender, receiver) = tokio::sync::broadcast::channel(16);
        let host = self.host;
        self.forwarding = Some(tokio::spawn(async move {
            loop {
                match source.recv().await {
                    Ok(change)
                        if match host {
                            Host::Person(id) => change.person == id,
                            Host::Organisation(id) => change.organisation == id,
                        } =>
                    {
                        if sender
                            .send(Change {
                                tenant: change.tenant,
                                user: None,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
        vec![Subscription { receiver }]
    }
}

/// `LIST` gates both panels; the host page already proved its record and the
/// panel reauthorizes each read and write against the affiliation owner.
macro_rules! embed {
    ($id:literal, $slot:literal, $kind:literal, $operation:literal) => {
        inventory::submit! { bilibi_module_registry::contributions::Contribution::new(
            bilibi_module_registry::contributions::EMBEDS, $id,
            bilibi_module_registry::contributions::Provenance { module: "core/affiliation", source: file!(), line: line!() },
            &bilibi_module_registry::contributions::Embed {
                slot: $slot,
                context: bilibi_module_registry::contributions::EmbedContext::Record { kind: $kind },
                service: SERVICE, operation: $operation,
                access: bilibi_module_registry::contributions::Access::Capability(LIST),
            }) }
    };
}
embed!(
    "affiliation.person",
    "person.affiliations",
    "core/person",
    "person"
);
embed!(
    "affiliation.organisation",
    "company.affiliations",
    "core/company",
    "organisation"
);

/// The facts of a contract input: a hidden or empty contact and an open date
/// are omitted, which the owner reads as clear or keep (`core.affiliation`).
fn facts_json(input: &AffiliationInput) -> serde_json::Map<String, Value> {
    let mut facts = serde_json::Map::new();
    for (key, value) in [
        ("title", &input.title),
        ("work_email", &input.work_email),
        ("work_phone", &input.work_phone),
    ] {
        if let Some(value) = value {
            facts.insert(key.into(), json!(value));
        }
    }
    for (key, date) in [
        ("effective_from", input.dates.from()),
        ("effective_to", input.dates.to()),
    ] {
        if let Some(date) = date {
            facts.insert(key.into(), json!(date.as_str()));
        }
    }
    facts
}
/// The owner's stale-version refusal, as its contract words it.
fn changed(error: &ContractError) -> bool {
    match error {
        ContractError::Backend(Error::Conflict | Error::Stale { .. }) => true,
        ContractError::InvalidInput(fields) => fields.contains_key("version"),
        _ => false,
    }
}

// Columns extend the list vocabulary.
bilibi_ui::record_fields! { "core/affiliation", pub(crate) mod fields {
    ORGANISATION_ID: bilibi_ui::RecordField::new("organisation_id", "Company", bilibi_ui::RecordFieldType::Integer).path("work.company.name:list"),
    TITLE: bilibi_ui::RecordField::new("title", "Role", bilibi_ui::RecordFieldType::String).personal(bilibi_ui::PersonalDataClass::FreeText).path("work.title:list"),
    WORK_EMAIL: bilibi_ui::RecordField::new("work_email", "Work email", bilibi_ui::RecordFieldType::String).personal(bilibi_ui::PersonalDataClass::Email).path("work.work_email:list"),
    WORK_PHONE: bilibi_ui::RecordField::new("work_phone", "Work phone", bilibi_ui::RecordFieldType::String).personal(bilibi_ui::PersonalDataClass::Phone).path("work.work_phone:list"),
    EFFECTIVE_FROM: bilibi_ui::RecordField::new("effective_from", "From", bilibi_ui::RecordFieldType::Date).excluded("Nested affiliation dates"),
    EFFECTIVE_TO: bilibi_ui::RecordField::new("effective_to", "To", bilibi_ui::RecordFieldType::Date).excluded("Nested affiliation dates"),
} }
