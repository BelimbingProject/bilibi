//! Personal data pages (`base/privacy.pages`): data-subject requests
//! (`/privacy/requests`, one request at `/privacy/requests/{id}`) and legal
//! holds (`/privacy/holds`), retention (`/privacy/retention`), plus the request document download
//! (`/privacy/requests/{id}/document`). The lists
//! follow the Events page (`apps/base/events/src/web.rs`).
//!
//! Every write is the module's agent contract (ADR 01), called through the
//! page's declared `PAGE_WRITES`: the page holds what the person asked for and
//! acts on that held request, never on a client value. A refusal is a flash;
//! a Step-up refusal goes to the host, which asks for the code and comes back.
use crate::{
    names::{Names, Who},
    person_choice::PersonChoice,
    record_choice::RecordChoice,
    ClassView, ConfirmedRecord, Hold, HoldTarget, Privacy, RequestKind, RequestView,
    RetentionAction, HOLD_MANAGE, REQUEST_APPROVE, REQUEST_RECEIVE, RETENTION_MANAGE,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_locale::Locales;
use bilibi_party_ids::OrganisationId;
use bilibi_personal_data::{Identifier, Located};
use bilibi_principal_directory::PrincipalDirectory;
use bilibi_records::{Records, Reference, Resolved};
use bilibi_tenancy::{OrganisationSearch, PartyProofs, Scope};
use bilibi_ui::{
    download::{Download, DownloadFuture, DownloadRequest, FileBody},
    forms::{error_sentence, Choice, Field, Form, InputKind},
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, ColumnsOutcome,
    ConfirmDialog, CreateButton, Fact, Facts, FilterToolbar, FlashMap, FlexRow, FlexTable, Header,
    Html, IconButton, IconKind, ListColumns, ListSpec, ListState, Modal, NamedKind, PageCounts,
    Pagination, RecordLink, RecordPicker, SectionHeading, StatusKind, TableEmpty, ToolbarControl,
    NO_FLASH,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/privacy",
    static REQUESTS = bilibi_table_columns::TableColumns::new("base_privacy_requests")
        .labels(&[
            ("approval_awaiting", "Waits for approval"),
            ("approval_request", "Approval request"),
            ("due_notified_at", "Reminded when due"),
            ("erased_at", "Details erased"),
            ("failure", "Why it failed"),
            ("finish_attempts", "Attempts to finish"),
            ("finish_error", "Why finishing failed"),
            ("received_impersonator", "Received while impersonating"),
            ("refused_reason", "Why it was refused"),
            ("verification", "How the person was verified"),
            ("verified_impersonator", "Verified while impersonating"),
        ])
        .references(&[
            ("company_id", "companies"),
            ("person_id", "persons"),
            ("received_by", "users"),
            ("received_impersonator", "users"),
            ("verified_by", "users"),
            ("verified_impersonator", "users"),
            ("approved_by", "users"),
            ("refused_by", "users"),
        ])
        .shown(&[
            ("person_id", "person"),
            ("received_at", "received"),
            ("due_at", "due"),
        ])
        .exclude(&[
            ("certificate_artifact", "The request's page opens the certificate"),
            ("export_artifact", "The request's page hands out the export"),
            ("finish_job_id", "The background queue's own number"),
        ]);
    static STORES = bilibi_table_columns::TableColumns::new("base_privacy_request_stores")
        .key(&["request_id", "store"])
        .shown(&[("result", "result")])
        .exclude(&[("request_id", "Every row is of the request this page shows")]);
    static HOLDS = bilibi_table_columns::TableColumns::new("base_privacy_holds")
        .labels(&[("release_reason", "Why it was released")])
        .references(&[("placed_by", "users"), ("released_by", "users")])
        .shown(&[
            ("person_id", "target"),
            ("record_kind", "target"),
            ("record_id", "target"),
            ("placed_at", "placed"),
        ]);
}

pub const REQUESTS_PATH: &str = "/privacy/requests";
pub const HOLDS_PATH: &str = "/privacy/holds";
pub const RETENTION_PATH: &str = "/privacy/retention";
pub(crate) const SERVICE: &str = "base/privacy.pages";
pub(crate) const DOWNLOADS: &str = "base/privacy.downloads";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const REQUEST_FORM: &str = "request";
/// Companies as the request dialog's picker names them.
const COMPANY: NamedKind<'static> = NamedKind {
    kind: "core/company",
    prefix: "company",
    label: "Company",
    page: Some("/companies"),
};
/// The company a picker hit raised (`record=company:<id>`).
fn get_company(value: &Value) -> Result<OrganisationId> {
    value
        .get("record")
        .and_then(Value::as_str)
        .and_then(|record| COMPANY.picked(record))
        .and_then(|id| OrganisationId::new(id).ok())
        .ok_or(Error::Invalid)
}
/// A field's refusals as sentences that name it (`error_sentence`).
fn sentences(errors: &BTreeMap<String, Vec<String>>, key: &str, label: &str) -> Vec<String> {
    errors
        .get(key)
        .map(|messages| {
            messages
                .iter()
                .map(|message| error_sentence(label, message))
                .collect()
        })
        .unwrap_or_default()
}
/// Drops the refusals of the fields whose value changed, so an error line
/// never stays under a field the person has already fixed.
fn drop_changed(
    errors: &mut BTreeMap<String, Vec<String>>,
    before: &HashMap<String, String>,
    after: &HashMap<String, String>,
) {
    errors.retain(|key, _| before.get(key) == after.get(key));
}
const HOLD_FORM: &str = "hold";
const NOTE_FORM: &str = "note";
const REVEAL_FORM: &str = "reveal";

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("privacy list spec")
});

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub privacy: Arc<Privacy>,
    pub contracts: Arc<PageContracts>,
    pub parties: Arc<PartyProofs>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub directory: Arc<PrincipalDirectory>,
    pub records: Arc<Records>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
fn parse(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)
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
fn clear_flash(flash: &mut Option<(StatusKind, String)>, value: &Value) {
    let key = value.get("key").and_then(Value::as_str);
    if flash
        .as_ref()
        .is_some_and(|(kind, _)| Some(kind.name()) == key)
    {
        *flash = None;
    }
}
async fn display(
    pages: &Pages,
    client: &tokio_postgres::Client,
    scope: &Scope,
) -> Result<DisplayContext> {
    let locale = pages.locales.resolve(client, scope, None).await?.locale;
    pages.display.display(client, scope, None, locale).await
}
/// An RFC 3339 instant that follows the reader's display settings.
fn when(display: &DisplayContext, id: &str, at: Option<&str>) -> Result<Html> {
    let Some(at) = at.and_then(|at| at.parse::<jiff::Timestamp>().ok()) else {
        return Ok(Html::text("—"));
    };
    let r = display.render(at, Format::DateTime, Precision::Minute);
    let instant =
        bilibi_ui::flex_table::Instant::new(&r.iso, &r.text, &r.company, &r.utc, r.mode.as_str());
    render(bilibi_ui::flex_table::InstantView {
        id,
        instant: &instant,
    })
}
fn status_badge(request: &RequestView) -> Result<Html> {
    let kind = match request.status.as_str() {
        "completed" => BadgeKind::Success,
        "refused" => BadgeKind::Neutral,
        "failed" => BadgeKind::Danger,
        _ if request.late => BadgeKind::Danger,
        "running" => BadgeKind::Warning,
        _ => BadgeKind::Neutral,
    };
    let label = match request.status.as_str() {
        "received" => "Received",
        "verified" => "Identity verified",
        "approved" => "Approved",
        "running" if request.late => "Running · late",
        "running" => "Running",
        "failed" => "Failed",
        "completed" => "Completed",
        "refused" => "Refused",
        _ => "Unknown",
    };
    let label = if request.late
        && !matches!(
            request.status.as_str(),
            "running" | "failed" | "completed" | "refused"
        ) {
        format!("{label} · late")
    } else {
        label.to_owned()
    };
    render(Badge::status(kind, &label))
}
/// Field errors from a refused contract, keyed by the form's field names.
fn field_errors(error: &ContractError) -> BTreeMap<String, Vec<String>> {
    match error {
        ContractError::InvalidInput(fields) => fields.clone().into_iter().collect(),
        _ => BTreeMap::new(),
    }
}
/// What a refused contract tells the person; Step-up and sign-in go to the host.
fn refusal(error: ContractError, denied: &str, failed: &str) -> Result<(StatusKind, String)> {
    match error {
        ContractError::Backend(error @ (Error::StepUpRequired { .. } | Error::Unauthorized)) => {
            Err(error)
        }
        ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
            Ok((StatusKind::Error, bilibi_ui::forbidden(denied)))
        }
        ContractError::Backend(Error::Conflict | Error::Stale { .. }) => {
            Ok((StatusKind::Error, bilibi_ui::stale_record().into()))
        }
        ContractError::InvalidInput(_) => Ok((
            StatusKind::Error,
            "Check the highlighted fields and try again.".into(),
        )),
        ContractError::Backend(Error::Invalid | Error::NotFound) => Ok((
            StatusKind::Error,
            "The record could not be saved as entered. Check the values and try again.".into(),
        )),
        _ => Ok((StatusKind::Error, failed.into())),
    }
}
fn call<'a>(
    scope: &'a Scope,
    credential: &'a str,
    event: &'static str,
    contract: &'static str,
) -> Call<'a> {
    Call {
        scope,
        credential,
        service: SERVICE,
        event,
        contract,
    }
}

#[derive(Template)]
#[template(path = "privacy_page.html")]
struct PageView<'a> {
    id: &'a str,
    flash: FlashMap<'a>,
    header: Html,
    body: Html,
    dialog: Html,
}

#[derive(Template)]
#[template(
    source = r#"<span class="tabular-nums text-ink">{{ text }}</span>"#,
    ext = "html"
)]
struct Mono<'a> {
    text: &'a str,
}

// ---------------------------------------------------------------- requests

fn request_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("id", "Request"),
        BuiltinColumn::new("kind", "Kind"),
        BuiltinColumn::new("person", "Person"),
        BuiltinColumn::new("status", "Status"),
        BuiltinColumn::new("received", "Received"),
        BuiltinColumn::new("due", "Due"),
    ]
}

/// The New request dialog's values and refusals.
#[derive(Default)]
struct RequestDialog {
    values: HashMap<String, String>,
    errors: BTreeMap<String, Vec<String>>,
    /// The chosen company, reproved as selectable on each view.
    company: Option<OrganisationId>,
    /// The company search text; its hits are read on each view.
    company_query: String,
    person: PersonChoice,
}

struct Requests {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    rows: Vec<RequestView>,
    dialog: Option<RequestDialog>,
    flash: Option<(StatusKind, String)>,
    redirect: Option<(String, String)>,
}
impl Requests {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            state: parse(query)?,
            // columns: REQUESTS
            columns: KeptColumns::later(
                views.clone(),
                "base-privacy-requests",
                ListColumns::mount("privacy-requests", request_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            rows: Vec::new(),
            dialog: None,
            flash: None,
            redirect: None,
        })
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?
        {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self
                .state
                .put_page(value.get("page").and_then(Value::as_str)),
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
            "clear-flash" => clear_flash(&mut self.flash, value),
            "new_request" => {
                self.flash = None;
                self.dialog = Some(RequestDialog::default());
            }
            "request_change" => {
                let Some(dialog) = self.dialog.as_mut() else {
                    return Ok(());
                };
                let values = params::form_values_checked(value, REQUEST_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                dialog.company_query = values.get("company_id_search").cloned().unwrap_or_default();
                let person_query = values.get("person_id_search").cloned().unwrap_or_default();
                dialog
                    .person
                    .search(&self.pages.records, db, scope, &person_query)
                    .await?;
                dialog.company = values
                    .get("company_id")
                    .and_then(|id| id.parse().ok())
                    .and_then(|id| OrganisationId::new(id).ok());
                drop_changed(&mut dialog.errors, &dialog.values, &values);
                dialog.values = values;
            }
            "pick_request_company" => {
                if let Some(dialog) = self.dialog.as_mut() {
                    let id = get_company(value)?;
                    dialog.company = Some(id);
                    dialog.company_query.clear();
                    dialog.errors.remove("company_id");
                }
            }
            "change_request_company" => {
                if let Some(dialog) = self.dialog.as_mut() {
                    dialog.company = None;
                }
            }
            "pick_request_person" => {
                if let Some(dialog) = self.dialog.as_mut() {
                    dialog
                        .person
                        .pick(&self.pages.records, db, scope, value)
                        .await?;
                    if dialog.person.is_chosen() {
                        dialog.errors.remove("person_id");
                    }
                }
            }
            "change_request_person" => {
                if let Some(dialog) = self.dialog.as_mut() {
                    dialog.person.clear();
                }
            }
            "close_modal" => self.dialog = None,
            "create" => {
                let Some(dialog) = self.dialog.as_mut() else {
                    return Ok(());
                };
                let values = params::form_values_checked(value, REQUEST_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let list = |key: &str| -> Vec<String> {
                    values.get(key).map_or_else(Vec::new, |text| {
                        text.split([',', ';', '\n'])
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect()
                    })
                };
                let kind = values.get("kind").cloned().unwrap_or_default();
                let input = json!({
                    "kind": kind,
                    "person_id": dialog.person.id().unwrap_or(0),
                    "company_id": dialog.company.map_or(0, |id| id.get()),
                    "emails": list("emails"), "phones": list("phones"),
                });
                dialog.values = values;
                // Every missing choice is named at once, under its own box.
                dialog.errors.clear();
                for (key, missing, message) in [
                    (
                        "kind",
                        kind.trim().is_empty(),
                        "Choose what the person asks for.",
                    ),
                    (
                        "person_id",
                        !dialog.person.is_chosen(),
                        "Choose the person the request is about.",
                    ),
                    (
                        "company_id",
                        dialog.company.is_none(),
                        "Choose the company that keeps the export or certificate.",
                    ),
                ] {
                    if missing {
                        dialog.errors.insert(key.into(), vec![message.into()]);
                    }
                }
                if !dialog.errors.is_empty() {
                    self.flash = None;
                    return Ok(());
                }
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(scope, credential, "create", "base.privacy.request.receive"),
                        input,
                    )
                    .await
                {
                    Ok(result) => {
                        let id = result["result"]["id"].as_i64().unwrap_or_default();
                        self.dialog = None;
                        self.redirect = Some((
                            format!("{REQUESTS_PATH}/{id}"),
                            format!("Request {id} recorded. Verify the requester's identity next."),
                        ));
                    }
                    Err(error) => {
                        dialog.errors = field_errors(&error);
                        self.flash = Some(refusal(
                            error,
                            "record requests",
                            "The request could not be recorded.",
                        )?);
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let display = display(&pages, client, scope).await?;
        let can_receive = effective_capabilities(&**client, scope)
            .await?
            .contains(REQUEST_RECEIVE);
        let search = self.state.search.trim().to_lowercase();
        let size = self.state.page_size as i64;
        let (mut rows, mut total) = pages
            .privacy
            .requests(
                &**client,
                scope,
                &search,
                false,
                self.state.offset() as i64,
                size,
            )
            .await?;
        if self
            .state
            .clamp_to_last_page((total as u64).div_ceil(self.state.page_size), true)
        {
            (rows, total) = pages
                .privacy
                .requests(
                    &**client,
                    scope,
                    &search,
                    false,
                    self.state.offset() as i64,
                    size,
                )
                .await?;
        }
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        self.rows = rows;
        let names = Names::read(
            &pages.directory,
            &**client,
            scope,
            self.rows.iter().flat_map(|request| {
                let mut ids = vec![(Who::Person, request.person.get())];
                ids.push((Who::User, request.received_by));
                ids.extend(request.verified_by.map(|id| (Who::User, id)));
                ids.extend(request.approved_by.map(|id| (Who::User, id)));
                ids
            }),
        )
        .await;
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.id.to_string());
        }
        let actions = if can_receive {
            render(CreateButton {
                noun: "Request",
                id: "privacy-new-request",
                event: "new_request",
                button_type: "button",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let header = render(Header {
            title: Html::text("Data-subject requests"),
            subtitle: REQUESTS_DESCRIPTION,
            actions,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let mut body = render(FilterToolbar::new(
            "privacy-requests-filters",
            vec![ToolbarControl::search(
                "privacy-requests-search",
                "search",
                "Search requests",
                &form["search"],
                "Search by person, request, kind or status...",
            )],
        ))?;
        let mut rows = Vec::with_capacity(self.rows.len());
        for request in &self.rows {
            let key = request.id.to_string();
            let href = format!("{REQUESTS_PATH}/{key}");
            let link = render(RecordLink {
                workspace: false,
                kind: "privacy.request",
                record_id: &key,
                href: &href,
                class: "",
                body: Html::text(&format!("#{key}")),
            })?;
            let mut row = FlexRow::new(key.clone())
                .slot("id", link)
                .slot("kind", Html::text(request.kind.label()))
                .slot("person", Html::text(&names.person(request.person.get())))
                .slot("status", status_badge(request)?)
                .slot(
                    "received",
                    when(
                        &display,
                        &format!("privacy-request-{key}-received"),
                        Some(&request.received_at),
                    )?,
                )
                .slot(
                    "due",
                    when(
                        &display,
                        &format!("privacy-request-{key}-due"),
                        Some(&request.due_at),
                    )?,
                );
            row.dom_id = Some(format!("privacy-request-{key}"));
            rows.push(row);
        }
        REQUESTS
            .load(
                db,
                scope,
                &mut self.columns,
                self.rows.iter().map(|request| request.id),
            )
            .await?;
        let client = db.get().await?;
        let mut table =
            FlexTable::new("privacy-requests", self.columns.flex_columns(), rows).pagination(
                Pagination::new("privacy-requests-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Data-subject requests";
        table.framed = false;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if search.is_empty() {
                "No requests yet."
            } else {
                "No requests match this search."
            })));
        }
        body.push(&render(Card {
            id: "privacy-requests-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        let (company_chosen, company_hits) = match &self.dialog {
            Some(dialog) => {
                let named = |companies: Vec<bilibi_tenancy::NamedOrganisation>| {
                    companies
                        .into_iter()
                        .filter(|company| !company.archived)
                        .map(|company| (company.id.get(), company.name))
                        .collect::<Vec<_>>()
                };
                let chosen = match dialog.company {
                    Some(id) => {
                        let ids = [id];
                        named(
                            pages
                                .parties
                                .selectable_organisations(
                                    &**client,
                                    scope,
                                    REQUEST_RECEIVE,
                                    OrganisationSearch::among(&ids),
                                )
                                .await?,
                        )
                        .into_iter()
                        .next()
                    }
                    None => None,
                };
                let hits = if chosen.is_none() && !dialog.company_query.trim().is_empty() {
                    named(
                        pages
                            .parties
                            .selectable_organisations(
                                &**client,
                                scope,
                                REQUEST_RECEIVE,
                                OrganisationSearch::text(&dialog.company_query),
                            )
                            .await?,
                    )
                } else {
                    Vec::new()
                };
                (chosen, hits)
            }
            None => (None, Vec::new()),
        };
        let dialog = match &self.dialog {
            Some(dialog) => {
                let field = |key: &str, label: &str| {
                    Field::in_form(REQUEST_FORM, key)
                        .id(format!("privacy-request-{}", key.replace('_', "-")))
                        .label(label)
                        .value(dialog.values.get(key).cloned().unwrap_or_default())
                        .errors(sentences(&dialog.errors, key, label))
                };
                let mut fields = render(
                    field("kind", "Kind")
                        .kind(InputKind::Select)
                        .prompt("Choose what the person asks for")
                        .options(vec![
                            Choice::new("Access (a copy of their data)", "access"),
                            Choice::new(
                                "Portability (their data, machine-readable)",
                                "portability",
                            ),
                            Choice::new("Erasure", "erasure"),
                        ])
                        .required(),
                )?;
                fields.push(&render(dialog.person.picker(
                    "privacy-request-person-id",
                    REQUEST_FORM,
                    ("pick_request_person", "change_request_person"),
                    sentences(&dialog.errors, "person_id", "Person"),
                ))?);
                fields.push(&render(
                    RecordPicker::named(
                        COMPANY,
                        "privacy-request-company-id",
                        REQUEST_FORM,
                        "company_id",
                        "Filed under company (keeps the export or certificate)",
                        &dialog.company_query,
                        &company_hits,
                        company_chosen
                            .as_ref()
                            .map(|(id, name)| (*id, name.as_str())),
                        ("pick_request_company", "change_request_company"),
                        sentences(&dialog.errors, "company_id", "Company"),
                    )
                    .required(),
                )?);
                fields.push(&render(
                    field("emails", "Emails the person gave").hint("Separate several with commas."),
                )?);
                fields.push(&render(
                    field("phones", "Phone numbers the person gave")
                        .hint("Separate several with commas."),
                )?);
                let mut actions = render(Button {
                    button_type: "button",
                    event: "close_modal",
                    body: Html::text("Cancel"),
                    ..Button::default()
                })?;
                actions.push(&render(Button {
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    working: "Recording…",
                    body: Html::text("Record request"),
                    ..Button::default()
                })?);
                let form = Form {
                    id: "privacy-request-form",
                    event: "request_change",
                    change: true,
                    body: fields,
                    actions,
                    ..Form::default()
                }
                .submit_event_unvalidated("create")
                .map_err(|_| Error::Internal)?;
                render(Modal {
                    id: "privacy-request-modal",
                    title: "New request",
                    cancel_event: "close_modal",
                    description: "Record the request before verifying identity.",
                    flash: Some(flash_map(&self.flash)),
                    body: form,
                    ..Modal::default()
                })?
            }
            None => Html::EMPTY,
        };
        PageView {
            id: "privacy-requests",
            flash: if self.dialog.is_some() {
                NO_FLASH
            } else {
                flash_map(&self.flash)
            },
            header,
            body,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

// ----------------------------------------------------------------- request

fn store_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("store", "Store"),
        BuiltinColumn::new("found", "Linked to the person"),
        BuiltinColumn::new("matched", "Matched by email or phone"),
        BuiltinColumn::new("state", "Answer"),
        BuiltinColumn::new("result", "Result"),
    ]
}
/// A store row: what it holds (before running) and its answer (after).
#[derive(Clone)]
struct StoreRow {
    store: String,
    label: String,
    found: Option<i64>,
    matched: Option<i64>,
    state: String,
    result: String,
    attempts: i32,
}
/// Matches shown at a time in the verification form.
const MATCH_BATCH: usize = 60;
enum Dialog {
    Verify {
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
        /// The candidates offered, held here so a forged index confirms nothing.
        candidates: Vec<(ConfirmedRecord, String)>,
        shown: usize,
        partial: Vec<String>,
    },
    /// A reader with restricted fields gives a reason before the export.
    Export {
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
    },
    Refuse {
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
    },
    Approve,
    RunAgain,
}
/// What a request's `finish_error` means for the operator, and what to do.
fn finish_reason(code: &str) -> String {
    match code {
        crate::documents::PDF_ENGINE_UNAVAILABLE => "no Chromium was found to print the certificate; set PDF Chromium executable in Settings".into(),
        crate::documents::PDF_RENDER_TIMED_OUT => "printing the certificate timed out; check PDF Chromium executable, or raise PDF browser start timeout or PDF render timeout in Settings".into(),
        code => code.replace('_', " "),
    }
}
/// Why a request's background work stopped, in plain words, from its code
/// (`cancelled_actor_refused`, `discarded_store_failed`, …).
fn stopped_because(code: &str) -> &'static str {
    match code {
        "cancelled_actor_refused" => "the person it runs as is no longer allowed to run it",
        code if code.starts_with("discarded_") => "a step kept failing until its retries ran out",
        _ => "its background work was stopped",
    }
}
struct RequestPage {
    pages: Pages,
    id: i64,
    columns: KeptColumns,
    rows_changed: bool,
    request: Option<RequestView>,
    rows: Vec<StoreRow>,
    dialog: Option<Dialog>,
    flash: Option<(StatusKind, String)>,
    /// The reason given for this export download, once.
    export_reason: Option<String>,
    /// What every store holds, located once per mounted page while the
    /// request is open (#565): a store's email and phone match can scan all
    /// it keeps, and the page renders after every input. A write from this
    /// page, or Find again, locates again.
    located: Option<Vec<(String, String, Located)>>,
}
fn summary(result: &Option<Value>) -> String {
    let Some(result) = result else {
        return "Nothing held".into();
    };
    let mut parts = Vec::new();
    if let Some(actions) = result.get("actions").and_then(Value::as_array) {
        for action in actions {
            parts.push(format!(
                "{} {} {}",
                action.get("count").and_then(Value::as_i64).unwrap_or(0),
                action.get("kind").and_then(Value::as_str).unwrap_or(""),
                action.get("action").and_then(Value::as_str).unwrap_or("")
            ));
        }
    }
    if let Some(kept) = result
        .get("kept")
        .and_then(Value::as_array)
        .filter(|k| !k.is_empty())
    {
        parts.push(format!("{} kept", kept.len()));
    }
    if let Some(files) = result
        .get("files")
        .and_then(Value::as_i64)
        .filter(|f| *f > 0)
    {
        parts.push(format!("{files} files listed"));
    }
    if let Some(left) = result
        .get("unconfirmed")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
    {
        parts.push(format!(
            "{left} found only by email or phone left unconfirmed"
        ));
    }
    if let Some(deferral) = result.get("deferral").filter(|d| !d.is_null()) {
        parts.push(format!(
            "deferred until {}",
            deferral
                .get("complete_by")
                .and_then(Value::as_str)
                .unwrap_or("?")
        ));
    }
    if parts.is_empty() {
        "Nothing held".into()
    } else {
        parts.join(" · ")
    }
}
/// What an access store's answer holds: its records are in the export, with
/// the files it listed and the email or phone matches it left unconfirmed.
fn access_summary(result: &Option<Value>) -> String {
    let mut parts = vec!["Exported".to_owned()];
    let count = |key: &str| {
        result
            .as_ref()
            .and_then(|result| result.get(key))
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
    };
    if let Some(files) = count("files") {
        parts.push(format!("{files} files listed"));
    }
    if let Some(left) = count("unconfirmed") {
        parts.push(format!(
            "{left} found only by email or phone left unconfirmed"
        ));
    }
    parts.join(" · ")
}
impl RequestPage {
    fn new(pages: Pages, id: i64) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            id,
            // columns: STORES
            columns: KeptColumns::later(
                views.clone(),
                "base-privacy-request-stores",
                ListColumns::mount("privacy-request-stores", store_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            request: None,
            rows: Vec::new(),
            dialog: None,
            flash: None,
            export_reason: None,
            located: None,
        })
    }
    fn version(&self) -> i64 {
        self.request.as_ref().map_or(0, |r| r.version)
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let id = self.id;
        match value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?
        {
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
            "clear-flash" => clear_flash(&mut self.flash, value),
            "locate_again" => self.located = None,
            "open_verify" => {
                if self.located.is_none() {
                    self.located = Some(self.pages.privacy.locate(db, scope, id).await?);
                }
                let mut candidates = Vec::new();
                let mut partial = Vec::new();
                for (store, label, found) in self.located.iter().flatten() {
                    if found.truncated {
                        partial.push(label.clone());
                    }
                    for candidate in &found.candidates {
                        candidates.push((
                            ConfirmedRecord {
                                store: store.clone(),
                                kind: candidate.kind.clone(),
                                id: candidate.id.clone(),
                            },
                            format!("{label}: {}", candidate.summary),
                        ));
                    }
                }
                self.dialog = Some(Dialog::Verify {
                    values: HashMap::new(),
                    errors: BTreeMap::new(),
                    shown: MATCH_BATCH.min(candidates.len()),
                    candidates,
                    partial,
                })
            }
            "open_export" => {
                self.dialog = Some(Dialog::Export {
                    values: HashMap::new(),
                    errors: BTreeMap::new(),
                })
            }
            "export_reason" => {
                let values = params::form_values_checked(value, REVEAL_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let reason = values.get("reason").map(|r| r.trim()).unwrap_or("");
                if reason.is_empty() || reason.chars().count() > 255 {
                    self.dialog = Some(Dialog::Export {
                        values,
                        errors: BTreeMap::from([(
                            "reason".to_owned(),
                            vec!["Give a case or ticket reference of 1-255 characters.".to_owned()],
                        )]),
                    });
                    return Ok(());
                }
                self.export_reason = Some(reason.to_owned());
                self.dialog = None;
            }
            "open_refuse" => {
                self.dialog = Some(Dialog::Refuse {
                    values: HashMap::new(),
                    errors: BTreeMap::new(),
                })
            }
            "request_approve" => self.dialog = Some(Dialog::Approve),
            "request_run_again" => self.dialog = Some(Dialog::RunAgain),
            "close_modal" | "cancel_approve" | "cancel_run_again" => self.dialog = None,
            "verify" | "refuse" => {
                let verify = value["type"] == "verify";
                let values = params::form_values_checked(value, NOTE_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if verify && value["more_matches"] == "true" {
                    if let Some(Dialog::Verify {
                        values: draft,
                        candidates,
                        shown,
                        ..
                    }) = &mut self.dialog
                    {
                        *draft = values;
                        *shown = (*shown + MATCH_BATCH).min(candidates.len());
                    }
                    return Ok(());
                }
                let note = values.get("note").cloned().unwrap_or_default();
                if note.trim().is_empty() {
                    let errors = BTreeMap::from([(
                        "note".to_owned(),
                        vec![if verify {
                            "Enter how the identity was checked."
                        } else {
                            "Enter why the request is refused."
                        }
                        .to_owned()],
                    )]);
                    self.flash = None;
                    match self.dialog.as_mut() {
                        Some(Dialog::Verify {
                            values: shown,
                            errors: named,
                            ..
                        }) if verify => {
                            *shown = values;
                            *named = errors;
                        }
                        Some(Dialog::Refuse {
                            values: shown,
                            errors: named,
                        }) if !verify => {
                            *shown = values;
                            *named = errors;
                        }
                        _ => {}
                    }
                    return Ok(());
                }
                let confirm: Vec<&ConfirmedRecord> = match &self.dialog {
                    Some(Dialog::Verify {
                        candidates, shown, ..
                    }) if verify => candidates
                        .iter()
                        .take(*shown)
                        .enumerate()
                        .filter(|(index, _)| {
                            values.get(&format!("c{index}")).map(String::as_str) == Some("true")
                        })
                        .map(|(_, (record, _))| record)
                        .collect(),
                    _ => Vec::new(),
                };
                let (event, contract, input) = if verify {
                    (
                        "verify",
                        "base.privacy.request.verify",
                        json!({"id": id, "version": self.version(), "verification": note, "confirm": confirm}),
                    )
                } else {
                    (
                        "refuse",
                        "base.privacy.request.refuse",
                        json!({"id": id, "version": self.version(), "reason": note}),
                    )
                };
                match self
                    .pages
                    .contracts
                    .submit(db, &call(scope, credential, event, contract), input)
                    .await
                {
                    Ok(_) => {
                        self.dialog = None;
                        self.located = None;
                        let erasure = self
                            .request
                            .as_ref()
                            .is_some_and(|r| r.kind == RequestKind::Erasure);
                        self.flash = Some((StatusKind::Success, match (verify, erasure) {
                            (true, true) => "Identity verified. Send the erasure for approval when it is ready.",
                            (true, false) => "Identity verified. A person with approval rights can now approve it.",
                            _ => "Request refused.",
                        }.into()));
                    }
                    Err(error) => {
                        let mut errors = field_errors(&error);
                        if let Some(message) =
                            errors.remove(if verify { "verification" } else { "reason" })
                        {
                            errors.insert("note".into(), message);
                        }
                        self.dialog = Some(match self.dialog.take() {
                            Some(Dialog::Verify {
                                candidates,
                                shown,
                                partial,
                                ..
                            }) if verify => Dialog::Verify {
                                values,
                                errors,
                                candidates,
                                shown,
                                partial,
                            },
                            _ => Dialog::Refuse { values, errors },
                        });
                        self.flash = Some(refusal(
                            error,
                            "change this request",
                            "The request could not be changed.",
                        )?);
                    }
                }
            }
            "approve" => {
                if !matches!(self.dialog.take(), Some(Dialog::Approve)) {
                    return Ok(());
                }
                let input = json!({"id": id, "version": self.version()});
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(scope, credential, "approve", "base.privacy.request.approve"),
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.located = None;
                        self.flash = Some((
                            StatusKind::Success,
                            "Approved. Every store is being answered in the background.".into(),
                        ))
                    }
                    Err(error) => {
                        self.flash = Some(refusal(
                            error,
                            "approve this request",
                            "The request could not be approved.",
                        )?)
                    }
                }
            }
            "run_again" => {
                if !matches!(self.dialog.take(), Some(Dialog::RunAgain)) {
                    return Ok(());
                }
                let input = json!({"id": id, "version": self.version()});
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(
                            scope,
                            credential,
                            "run_again",
                            "base.privacy.request.run_again",
                        ),
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.located = None;
                        self.flash = Some((
                            StatusKind::Success,
                            "Running again. Every store that had not answered is asked again in the background.".into(),
                        ))
                    }
                    Err(error) => {
                        self.flash = Some(refusal(
                            error,
                            "run this request again",
                            "The request could not be run again.",
                        )?)
                    }
                }
            }
            "submit" => {
                let input = json!({"id": id, "version": self.version()});
                match self.pages.contracts.submit(db, &call(scope, credential, "submit", "base.privacy.erasure.submit"), input).await {
                    Ok(_) => {
                        self.located = None;
                        self.flash = Some((StatusKind::Success, "Sent for approval. Someone independent of this request decides on Waiting for me.".into()));
                    }
                    Err(error) => {
                        self.flash = Some(refusal(
                            error,
                            "send this erasure for approval",
                            "The erasure could not be sent. Check that its approval rules are published on Approval rules.",
                        )?)
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let display = display(&pages, client, scope).await?;
        let capabilities = effective_capabilities(&**client, scope).await?;
        let (can_receive, can_approve) = (
            capabilities.contains(REQUEST_RECEIVE),
            capabilities.contains(REQUEST_APPROVE),
        );
        let request = pages.privacy.request(&**client, scope, self.id).await?;
        // The version every write from this page sends: the one shown.
        self.request = Some(request.clone());
        let names = Names::read(
            &pages.directory,
            &**client,
            scope,
            [(Who::Person, request.person.get())]
                .into_iter()
                .chain([(Who::User, request.received_by)])
                .chain(request.verified_by.map(|id| (Who::User, id)))
                .chain(request.approved_by.map(|id| (Who::User, id))),
        )
        .await;
        let restrictions = bilibi_authz::fields::restricted(&**client, scope).await?;
        let restricted = !restrictions.values().all(|fields| fields.is_empty());
        // The emails and phones given are a person's contacts: shown as the
        // reader sees a Contact's email and phone (partial when masked, not at
        // all when withheld), never in full past a mask.
        let contact_masks = bilibi_authz::fields::masks_for(&**client, scope, "persons").await?;
        let contact_restricted = restrictions.get("persons").cloned().unwrap_or_default();
        db.release();
        let shown = |field: &str, value: &str| match contact_masks.get(field) {
            Some(kind) => bilibi_authz::fields::partial(kind, value),
            None if contact_restricted.contains(field) => "restricted".to_owned(),
            None => value.to_owned(),
        };
        let identifiers = if request.identifiers.is_empty() {
            "None given".to_owned()
        } else {
            request
                .identifiers
                .iter()
                .map(|i| match i {
                    Identifier::Email(value) => shown("email", value),
                    Identifier::Phone(value) => shown("phone", value),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        // An erasure waiting for approval is recalled or decided first.
        let open = matches!(request.status.as_str(), "received" | "verified")
            && !request.approval_awaiting;
        let erasure = request.kind == RequestKind::Erasure;
        if open && self.located.is_none() {
            self.located = Some(match pages.privacy.locate(db, scope, self.id).await {
                Ok(found) => found,
                Err(_) => {
                    self.flash = Some((
                        StatusKind::Warning,
                        "Search failed. Select Find again.".into(),
                    ));
                    Vec::new()
                }
            });
        }
        let mut rows: BTreeMap<String, StoreRow> = BTreeMap::new();
        for (store, label) in pages.privacy.stores() {
            rows.insert(
                store.into(),
                StoreRow {
                    store: store.into(),
                    label: label.into(),
                    found: None,
                    matched: None,
                    state: "—".into(),
                    result: "—".into(),
                    attempts: 0,
                },
            );
        }
        for (store, _, found) in self.located.iter().flatten().filter(|_| open) {
            if let Some(row) = rows.get_mut(store) {
                row.found = Some(found.kinds.iter().map(|k| k.by_person).sum());
                row.matched = Some(found.kinds.iter().map(|k| k.by_identifier).sum());
            }
        }
        for progress in &request.stores {
            let row = rows
                .entry(progress.store.clone())
                .or_insert_with(|| StoreRow {
                    store: progress.store.clone(),
                    label: progress.label.clone(),
                    found: None,
                    matched: None,
                    state: String::new(),
                    result: String::new(),
                    attempts: 0,
                });
            row.state = match progress.state.as_str() {
                "pending" if request.status == "failed" => match progress.last_error.as_deref() {
                    Some(code)
                        if code.starts_with("cancelled_") || code.starts_with("discarded_") =>
                    {
                        format!("Stopped: {}", stopped_because(code))
                    }
                    _ => "Not answered yet".into(),
                },
                "pending" if progress.attempts > 0 => format!(
                    "Retrying ({})",
                    progress.last_error.as_deref().unwrap_or("failed")
                ),
                "pending" => "Working".into(),
                "answered" => "Answered".into(),
                "deferred" => "Deferred".into(),
                "unmounted" => "Not asked: no longer installed".into(),
                other => other.into(),
            };
            row.result = if progress.state == "unmounted" {
                "—".into()
            } else if matches!(request.kind, RequestKind::Access | RequestKind::Portability)
                && progress.state == "answered"
            {
                access_summary(&progress.result)
            } else {
                summary(&progress.result)
            };
            row.attempts = progress.attempts;
        }
        self.rows = rows.into_values().collect();
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.store.clone());
        }
        let mut actions = Html::EMPTY;
        if can_receive && request.status == "received" {
            actions.push(&render(Button {
                variant: ButtonVariant::Primary,
                event: "open_verify",
                id: "privacy-verify",
                body: Html::text("Verify identity"),
                ..Button::default()
            })?);
        }
        if can_approve && request.status == "verified" && !erasure {
            actions.push(&render(Button {
                variant: ButtonVariant::Primary,
                event: "request_approve",
                id: "privacy-approve",
                body: Html::text("Approve"),
                ..Button::default()
            })?);
        }
        if can_approve && request.status == "failed" {
            actions.push(&render(Button {
                variant: ButtonVariant::Primary,
                event: "request_run_again",
                id: "privacy-run-again",
                body: Html::text("Run again"),
                ..Button::default()
            })?);
        }
        if can_receive && erasure && open && request.status == "verified" {
            actions.push(&render(Button {
                variant: ButtonVariant::Primary,
                event: "submit",
                working: "Sending…",
                id: "privacy-submit",
                body: Html::text("Send for approval"),
                ..Button::default()
            })?);
        }
        let approval = request
            .approval_request
            .filter(|_| request.approval_awaiting)
            .map(|round| format!("/workflow/approvals/{round}"));
        if let Some(href) = &approval {
            actions.push(&render(Button {
                variant: ButtonVariant::Primary,
                href,
                id: "privacy-approval",
                body: Html::text("Open approval"),
                ..Button::default()
            })?);
        }
        if can_receive && open {
            actions.push(&render(Button {
                event: "open_refuse",
                id: "privacy-refuse",
                body: Html::text("Refuse"),
                ..Button::default()
            })?);
        }
        if request.export_artifact.is_some() && restricted && self.export_reason.is_none() {
            actions.push(&render(Button {
                event: "open_export",
                id: "privacy-document",
                body: Html::text("Download export"),
                ..Button::default()
            })?);
        } else if request.export_artifact.is_some() || request.certificate_artifact.is_some() {
            let path = format!("{REQUESTS_PATH}/{}/document", request.id);
            let href = match (&self.export_reason, request.export_artifact.is_some()) {
                (Some(reason), true) => params::address(
                    &path,
                    &HashMap::from([("reason".to_owned(), reason.clone())]),
                ),
                _ => path,
            };
            let label = if request.export_artifact.is_some() {
                "Download export"
            } else {
                "Download certificate"
            };
            actions.push(&render(Button {
                href: &href,
                id: "privacy-document",
                body: Html::text(label),
                ..Button::default()
            })?);
        }
        let title = format!("{} request #{}", request.kind.label(), request.id);
        let header = render(Header {
            title: Html::text(&title),
            actions,
            ..Header::default()
        })?;
        let facts = render(Facts {
            id: "privacy-request-facts",
            items: vec![
                Fact {
                    title: "Status",
                    id: "privacy-request-status",
                    value: status_badge(&request)?,
                },
                Fact {
                    title: "Person",
                    id: "privacy-request-person",
                    value: Html::text(&names.person(request.person.get())),
                },
                Fact {
                    title: "Emails and phones given",
                    id: "privacy-request-identifiers",
                    value: Html::text(&identifiers),
                },
                Fact {
                    title: "Received",
                    id: "privacy-request-received",
                    value: {
                        let mut v = when(
                            &display,
                            "privacy-request-received-at",
                            Some(&request.received_at),
                        )?;
                        v.push(&Html::text(&format!(
                            " by {}",
                            names.user(request.received_by)
                        )));
                        v
                    },
                },
                Fact {
                    title: "Due",
                    id: "privacy-request-due",
                    value: when(&display, "privacy-request-due-at", Some(&request.due_at))?,
                },
                Fact {
                    title: "Identity check",
                    id: "privacy-request-verification",
                    value: Html::text(
                        request
                            .verification
                            .as_deref()
                            .unwrap_or("Not yet verified"),
                    ),
                },
                Fact {
                    title: "Confirmed matches",
                    id: "privacy-request-confirmed",
                    value: Html::text(&if request.confirmed.is_empty() {
                        "None".to_owned()
                    } else {
                        request
                            .confirmed
                            .iter()
                            .map(|c| format!("{} {}", c.kind, c.id))
                            .collect::<Vec<_>>()
                            .join(", ")
                    }),
                },
                Fact {
                    title: "Approved",
                    id: "privacy-request-approved",
                    value: if let Some(by) = request.approved_by {
                        let mut v = when(
                            &display,
                            "privacy-request-approved-at",
                            request.approved_at.as_deref(),
                        )?;
                        v.push(&Html::text(&format!(" by {}", names.user(by))));
                        v
                    } else {
                        Html::text(if request.approval_awaiting {
                            "Waiting for approval"
                        } else {
                            "Not yet approved"
                        })
                    },
                },
                Fact {
                    title: "Outcome",
                    id: "privacy-request-outcome",
                    value: match (
                        &request.refused_reason,
                        &request.completed_at,
                        &request.finish_error,
                    ) {
                        (Some(reason), _, _) => Html::text(&format!("Refused: {reason}")),
                        _ if request.failure.is_some() => Html::text(&format!(
                            "Failed: {}. Fix the cause, then run it again.",
                            stopped_because(request.failure.as_deref().unwrap_or_default())
                        )),
                        (None, Some(at), _) => {
                            let mut v = Html::text("Completed ");
                            v.push(&when(&display, "privacy-request-completed-at", Some(at))?);
                            v
                        }
                        (None, None, Some(code)) => Html::text(&format!(
                            "Finishing failed {} time(s): {}. It is retried.",
                            request.finish_attempts,
                            finish_reason(code)
                        )),
                        _ => Html::text("Open"),
                    },
                },
            ],
        })?;
        let mut body = render(Card {
            id: "privacy-request-card",
            body: facts,
            ..Card::default()
        })?;
        let find_again = if open {
            render(Button {
                event: "locate_again",
                id: "privacy-locate-again",
                body: Html::text("Find again"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        body.push(&render(SectionHeading {
            title: "Stores",
            id: "privacy-request-stores-heading",
            actions: find_again,
            ..SectionHeading::default()
        })?);
        let mut table_rows = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let count = |n: Option<i64>| n.map_or_else(|| "—".to_owned(), |n| n.to_string());
            let mut flex = FlexRow::new(row.store.clone())
                .slot("store", Html::text(&row.label))
                .slot("found", Html::text(&count(row.found)))
                .slot("matched", Html::text(&count(row.matched)))
                .slot("state", Html::text(&row.state))
                .slot("result", Html::text(&row.result));
            flex.dom_id = Some(format!(
                "privacy-store-{}",
                row.store.replace(['/', '.', '_'], "-")
            ));
            let _ = row.attempts;
            table_rows.push(flex);
        }
        let keys = self.rows.iter().map(|row| {
            let stored = bilibi_table_columns::composite(&[&self.id, &row.store]);
            (row.store.clone(), stored)
        });
        STORES
            .load_keyed(db, scope, &mut self.columns, keys)
            .await?;
        let mut table = FlexTable::new(
            "privacy-request-stores",
            self.columns.flex_columns(),
            table_rows,
        );
        self.columns.apply_to(&mut table);
        table.caption = "Stores";
        table.framed = false;
        if self.rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No module on this server keeps personal data.",
            )));
        }
        body.push(&render(Card {
            id: "privacy-request-stores-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        let note_form = |event: &'static str,
                         label: &str,
                         hint: &str,
                         values: &HashMap<String, String>,
                         errors: &BTreeMap<String, Vec<String>>,
                         submit: &str,
                         before: Html|
         -> Result<Html> {
            let mut body = before;
            let field = Field::in_form(NOTE_FORM, "note")
                .id("privacy-note")
                .label(label)
                .kind(InputKind::Textarea)
                .hint(hint)
                .value(values.get("note").cloned().unwrap_or_default())
                .errors(sentences(errors, "note", label))
                .required();
            let mut actions = render(Button {
                button_type: "button",
                event: "close_modal",
                body: Html::text("Cancel"),
                ..Button::default()
            })?;
            actions.push(&render(Button {
                button_type: "submit",
                variant: ButtonVariant::Primary,
                body: Html::text(submit),
                ..Button::default()
            })?);
            body.push(&render(field)?);
            // The page names an empty box under it, not the browser's pop-up.
            Form {
                id: "privacy-note-form",
                event,
                body,
                actions,
                ..Form::default()
            }
            .submit_event_unvalidated("")
            .map_err(|_| Error::Internal)
        };
        let dialog = match &self.dialog {
            Some(Dialog::Verify {
                values,
                errors,
                candidates,
                shown,
                partial,
            }) => {
                let mut body = Html::EMPTY;
                if self.located.as_ref().is_some_and(Vec::is_empty) {
                    body.push(&Html::text(
                        "Search failed. Cancel and select Find again before verifying.",
                    ));
                }
                if !candidates.is_empty() || !partial.is_empty() {
                    body.push(&render(SectionHeading {
                        title: "Found only by email or phone",
                        id: "privacy-verify-candidates",
                        description: "Tick only records that belong to this person.",
                        ..SectionHeading::default()
                    })?);
                    for label in partial {
                        body.push(&Html::text(&format!("More matches may exist in {label}.")));
                    }
                    for (index, (_, summary)) in candidates.iter().take(*shown).enumerate() {
                        let key = format!("c{index}");
                        body.push(&render(
                            Field::in_form(NOTE_FORM, &key)
                                .id(format!("privacy-verify-candidate-{index}"))
                                .kind(InputKind::Checkbox)
                                .label(summary)
                                .checked(values.get(&key).map(String::as_str) == Some("true")),
                        )?);
                    }
                    if *shown < candidates.len() {
                        let count = if partial.is_empty() {
                            format!("Showing {shown} of {} matches.", candidates.len())
                        } else {
                            format!("Showing {shown} matches.")
                        };
                        body.push(&Html::text(&count));
                        body.push(&render(Button {
                            id: "privacy-more-matches",
                            button_type: "submit",
                            name: "more_matches",
                            value: "true",
                            body: Html::text("Show more"),
                            ..Button::default()
                        })?);
                    }
                    body.push(&Html::text(
                        "You cannot change your selection after verification.",
                    ));
                }
                // The ticks are part of the form, so they post with the note.
                let body = note_form(
                    "verify",
                    "How the identity was checked",
                    "",
                    values,
                    errors,
                    "Verify",
                    body,
                )?;
                render(Modal {
                    id: "privacy-verify-modal",
                    title: "Verify identity",
                    cancel_event: "close_modal",
                    description: "Record how you checked the person’s identity.",
                    flash: Some(flash_map(&self.flash)),
                    body,
                    ..Modal::default()
                })?
            }
            Some(Dialog::Export { values, errors }) => {
                let field = Field::in_form(REVEAL_FORM, "reason")
                    .id("privacy-export-reason")
                    .label("Reason")
                    .hint("Case or ticket reference recorded with this download.")
                    .value(values.get("reason").cloned().unwrap_or_default())
                    .errors(errors.get("reason").cloned().unwrap_or_default())
                    .required();
                let mut actions = render(Button {
                    button_type: "button",
                    event: "close_modal",
                    body: Html::text("Cancel"),
                    ..Button::default()
                })?;
                actions.push(&render(Button {
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Continue"),
                    ..Button::default()
                })?);
                render(Modal {
                    id: "privacy-export-modal",
                    title: "Download export",
                    cancel_event: "close_modal",
                    description: "Shows every field in full, including masked and withheld values (needs reveal permission and a reason).",
                    flash: Some(flash_map(&self.flash)),
                    body: render(Form {
                        id: "privacy-export-form",
                        event: "export_reason",
                        body: render(field)?,
                        actions,
                        ..Form::default()
                    })?,
                    ..Modal::default()
                })?
            }
            Some(Dialog::Refuse { values, errors }) => render(Modal {
                id: "privacy-refuse-modal",
                title: "Refuse request",
                cancel_event: "close_modal",
                description: "Reason kept with the refused request.",
                flash: Some(flash_map(&self.flash)),
                body: note_form(
                    "refuse",
                    "Reason",
                    "For example: identity could not be verified.",
                    values,
                    errors,
                    "Refuse",
                    Html::EMPTY,
                )?,
                ..Modal::default()
            })?,
            Some(Dialog::RunAgain) => {
                let (consequence, detail) = if request.kind == RequestKind::Erasure {
                    (
                        format!("Continue erasing {}'s data?", names.person(request.person.get())),
                        "Every store that has not answered erases what is approved, in the background, as you. Records under a legal hold are kept. This cannot be undone.".to_owned(),
                    )
                } else {
                    (
                        format!("Ask again for {}'s data?", names.person(request.person.get())),
                        "Every store that has not answered adds its records, in the background, as you.".to_owned(),
                    )
                };
                let dialog = ConfirmDialog {
                    id: "privacy-run-again-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Run again",
                    working: "Starting…",
                    confirm_event: "run_again",
                    cancel_event: "cancel_run_again",
                };
                if request.kind == RequestKind::Erasure {
                    render(dialog.destructive())?
                } else {
                    render(dialog)?
                }
            }
            Some(Dialog::Approve) => {
                let (consequence, detail) = if request.kind == RequestKind::Erasure {
                    (
                        format!("Erase {}'s data in every store?", names.person(request.person.get())),
                        "Personal fields are replaced with [erased], files are removed and earlier audit values are cleared. Records under a legal hold are kept. This cannot be undone.".to_owned(),
                    )
                } else {
                    (format!("Export {}'s data from every store?", names.person(request.person.get())), "Each store adds its records to one export, downloadable for a limited time.".to_owned())
                };
                let dialog = ConfirmDialog {
                    id: "privacy-approve-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Approve",
                    working: "Approving…",
                    confirm_event: "approve",
                    cancel_event: "cancel_approve",
                };
                if request.kind == RequestKind::Erasure {
                    render(dialog.destructive())?
                } else {
                    render(dialog)?
                }
            }
            None => Html::EMPTY,
        };
        let shows_modal = matches!(
            self.dialog,
            Some(Dialog::Verify { .. } | Dialog::Refuse { .. } | Dialog::Export { .. })
        );
        PageView {
            id: "privacy-request",
            flash: if shows_modal {
                NO_FLASH
            } else {
                flash_map(&self.flash)
            },
            header,
            body,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

// ------------------------------------------------------------------- holds

fn hold_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("id", "Hold"),
        BuiltinColumn::new("target", "Holds"),
        BuiltinColumn::new("reason", "Reason"),
        BuiltinColumn::new("placed", "Placed"),
        BuiltinColumn::new("status", "Status"),
    ]
}
enum HoldDialog {
    Place {
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
        person: PersonChoice,
        record: Box<RecordChoice>,
    },
    Release {
        hold: i64,
        /// What the hold keeps, as the list names it.
        target: String,
        values: HashMap<String, String>,
        errors: BTreeMap<String, Vec<String>>,
    },
}
struct Holds {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    rows: Vec<Hold>,
    /// What each listed hold keeps, as the list names it, by hold ID.
    targets: HashMap<i64, String>,
    dialog: Option<HoldDialog>,
    flash: Option<(StatusKind, String)>,
}
/// What a hold keeps, named as the hold's pickers name it: a person with
/// "(everything)", one record by its name and the noun of its kind ("John
/// Smith (contact)"). A record the reader cannot see, or that was removed,
/// is named by its kind alone.
fn target_text(
    target: &HoldTarget,
    names: &Names,
    records: &Records,
    resolved: &HashMap<(String, String), Resolved>,
) -> String {
    match target {
        HoldTarget::Person { person } => format!("{} (everything)", names.person(person.get())),
        HoldTarget::Record { kind, id } => {
            let noun = records.kind_nouns(kind).0;
            match resolved
                .get(&(kind.clone(), id.to_string()))
                .and_then(|record| record.label.as_deref())
            {
                Some(label) => format!("{label} ({noun})"),
                None => {
                    let mut chars = noun.chars();
                    let noun = chars
                        .next()
                        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                        .unwrap_or_default();
                    format!("{noun} not available to you")
                }
            }
        }
    }
}
impl Holds {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            state: parse(query)?,
            // columns: HOLDS
            columns: KeptColumns::later(
                views.clone(),
                "base-privacy-holds",
                ListColumns::mount("privacy-holds", hold_columns()).map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            rows: Vec::new(),
            targets: HashMap::new(),
            dialog: None,
            flash: None,
        })
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?
        {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self
                .state
                .put_page(value.get("page").and_then(Value::as_str)),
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
            "clear-flash" => clear_flash(&mut self.flash, value),
            "new_hold" => {
                self.flash = None;
                self.dialog = Some(HoldDialog::Place {
                    values: HashMap::new(),
                    errors: BTreeMap::new(),
                    person: PersonChoice::default(),
                    record: Box::default(),
                });
            }
            "open_release" => {
                let hold = value
                    .get("value")
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0);
                // Released or gone since the list was drawn: the redraw shows that.
                if self
                    .rows
                    .iter()
                    .any(|h| h.id == hold && h.released_at.is_none())
                {
                    self.flash = None;
                    self.dialog = Some(HoldDialog::Release {
                        hold,
                        target: self.targets.get(&hold).cloned().unwrap_or_default(),
                        values: HashMap::new(),
                        errors: BTreeMap::new(),
                    });
                }
            }
            "close_modal" => self.dialog = None,
            "hold_change" => {
                let kinds = self.pages.privacy.held_record_kinds();
                let Some(HoldDialog::Place {
                    values,
                    errors,
                    person,
                    record,
                }) = self.dialog.as_mut()
                else {
                    return Ok(());
                };
                let changed = params::form_values_checked(value, HOLD_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                drop_changed(errors, values, &changed);
                *values = changed;
                let query = values.get("person_id_search").cloned().unwrap_or_default();
                person
                    .search(&self.pages.records, db, scope, &query)
                    .await?;
                let query = values.get("record_search").cloned().unwrap_or_default();
                record
                    .search(&self.pages.records, db, scope, &kinds, &query)
                    .await?;
            }
            "pick_hold_record" => {
                let kinds = self.pages.privacy.held_record_kinds();
                if let Some(HoldDialog::Place { errors, record, .. }) = self.dialog.as_mut() {
                    record
                        .pick(&self.pages.records, db, scope, &kinds, value)
                        .await?;
                    if record.is_chosen() {
                        errors.remove("record");
                    }
                }
            }
            "change_hold_record" => {
                if let Some(HoldDialog::Place { record, .. }) = self.dialog.as_mut() {
                    record.clear();
                }
            }
            "pick_hold_person" => {
                if let Some(HoldDialog::Place { errors, person, .. }) = self.dialog.as_mut() {
                    person.pick(&self.pages.records, db, scope, value).await?;
                    if person.is_chosen() {
                        errors.remove("person_id");
                    }
                }
            }
            "change_hold_person" => {
                if let Some(HoldDialog::Place { person, .. }) = self.dialog.as_mut() {
                    person.clear();
                }
            }
            "place" => {
                let Some(HoldDialog::Place {
                    values,
                    errors,
                    person,
                    record,
                }) = self.dialog.as_mut()
                else {
                    return Ok(());
                };
                *values = params::form_values_checked(value, HOLD_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let text = |key: &str| {
                    values
                        .get(key)
                        .map(|v| v.trim().to_owned())
                        .unwrap_or_default()
                };
                let held = record.target();
                let reason = text("reason");
                let on_record = text("target") == "record";
                // Every missing value is named at once, under its own box.
                errors.clear();
                for (key, missing, message) in [
                    (
                        "person_id",
                        !on_record && !person.is_chosen(),
                        "Choose the person whose data the hold keeps.",
                    ),
                    (
                        "record",
                        on_record && held.is_none(),
                        "Choose the record the hold keeps.",
                    ),
                    ("reason", reason.is_empty(), "Enter a case reference."),
                ] {
                    if missing {
                        errors.insert(key.into(), vec![message.into()]);
                    }
                }
                if !errors.is_empty() {
                    self.flash = None;
                    return Ok(());
                }
                let input = if let (true, Some((kind, id))) = (on_record, &held) {
                    json!({"record_kind": kind, "record_id": id, "reason": reason})
                } else {
                    json!({"person_id": person.id(), "reason": reason})
                };
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(scope, credential, "place", "base.privacy.hold.place"),
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.dialog = None;
                        self.flash = Some((
                            StatusKind::Success,
                            "Legal hold placed. Erasure and sweeps now keep what it names.".into(),
                        ));
                    }
                    Err(error) => {
                        if let Some(HoldDialog::Place { errors, .. }) = self.dialog.as_mut() {
                            *errors = field_errors(&error);
                            // A person or record holds one active hold at a
                            // time: say so under the field that names it.
                            if errors.remove("version").is_some() {
                                let (key, message) = if on_record {
                                    ("record", "This record is already on hold. Release that hold to place a new one.")
                                } else {
                                    ("person_id", "This person is already on hold. Release that hold to place a new one.")
                                };
                                errors.insert(key.into(), vec![message.into()]);
                            }
                            // Removed since it was chosen: say so under Record.
                            if errors.remove("record_id").is_some()
                                | errors.remove("record_kind").is_some()
                            {
                                errors.insert(
                                    "record".into(),
                                    vec!["This record no longer exists. Choose another.".into()],
                                );
                            }
                        }
                        self.flash = Some(refusal(
                            error,
                            "place legal holds",
                            "The hold could not be placed.",
                        )?);
                    }
                }
            }
            "release" => {
                let Some(HoldDialog::Release { hold, target, .. }) = &self.dialog else {
                    return Ok(());
                };
                let (hold, target) = (*hold, target.clone());
                let values = params::form_values_checked(value, NOTE_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let note = values.get("note").cloned().unwrap_or_default();
                if note.trim().is_empty() {
                    self.flash = None;
                    self.dialog = Some(HoldDialog::Release {
                        hold,
                        target,
                        values,
                        errors: BTreeMap::from([(
                            "note".to_owned(),
                            vec!["Enter why the hold is released.".to_owned()],
                        )]),
                    });
                    return Ok(());
                }
                let input = json!({"id": hold, "reason": note});
                match self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call(scope, credential, "release", "base.privacy.hold.release"),
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.dialog = None;
                        self.flash = Some((StatusKind::Success, format!("Hold {hold} released. The next erasure or sweep acts on what it kept.")));
                    }
                    Err(error) => {
                        let mut errors = field_errors(&error);
                        if let Some(message) = errors.remove("reason") {
                            errors.insert("note".into(), message);
                        }
                        self.flash = Some(refusal(
                            error,
                            "release legal holds",
                            "The hold could not be released.",
                        )?);
                        self.dialog = Some(HoldDialog::Release {
                            hold,
                            target,
                            values,
                            errors,
                        });
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let search = self.state.search.trim().to_lowercase();
        let size = self.state.page_size as i64;
        let mut page = pages
            .privacy
            .holds_shown(db, scope, &search, self.state.offset() as i64, size)
            .await?;
        if self
            .state
            .clamp_to_last_page((page.total as u64).div_ceil(self.state.page_size), true)
        {
            page = pages
                .privacy
                .holds_shown(db, scope, &search, self.state.offset() as i64, size)
                .await?;
        }
        let client = db.get().await?;
        let display = display(&pages, client, scope).await?;
        let can_manage = effective_capabilities(&**client, scope)
            .await?
            .contains(HOLD_MANAGE);
        let counts = PageCounts::new(self.state.page, self.state.page_size, page.total as u64);
        self.rows = page.holds;
        let names = Names::read(
            &pages.directory,
            &**client,
            scope,
            self.rows.iter().flat_map(|hold| {
                let mut ids = vec![(Who::User, hold.placed_by)];
                if let HoldTarget::Person { person } = &hold.target {
                    ids.push((Who::Person, person.get()));
                }
                ids
            }),
        )
        .await;
        // Held records are named with the reader's permissions, as the
        // picker that chose them named them.
        let references: Vec<Reference> = self
            .rows
            .iter()
            .filter_map(|hold| match &hold.target {
                HoldTarget::Record { kind, id } => {
                    Some(Reference::new(kind.as_str(), id.to_string()))
                }
                HoldTarget::Person { .. } => None,
            })
            .collect();
        let resolved: HashMap<(String, String), Resolved> = if references.is_empty() {
            HashMap::new()
        } else {
            pages
                .records
                .resolve(db, scope, &references)
                .await?
                .into_iter()
                .map(|record| {
                    (
                        (record.reference.kind.clone(), record.reference.id.clone()),
                        record,
                    )
                })
                .collect()
        };
        self.targets = self
            .rows
            .iter()
            .map(|hold| {
                (
                    hold.id,
                    target_text(&hold.target, &names, &pages.records, &resolved),
                )
            })
            .collect();
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.id.to_string());
        }
        let actions = if can_manage {
            render(CreateButton {
                noun: "Hold",
                id: "privacy-new-hold",
                event: "new_hold",
                button_type: "button",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let header = render(Header {
            title: Html::text("Legal holds"),
            subtitle: HOLDS_DESCRIPTION,
            actions,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let mut body = render(FilterToolbar::new(
            "privacy-holds-filters",
            vec![ToolbarControl::search(
                "privacy-holds-search",
                "search",
                "Search holds",
                &form["search"],
                "Search by hold, target or reason...",
            )],
        ))?;
        let mut rows = Vec::with_capacity(self.rows.len());
        for hold in &self.rows {
            let key = hold.id.to_string();
            let status = match &hold.released_at {
                None => render(Badge::status(BadgeKind::Warning, "Active"))?,
                Some(at) => {
                    let mut body = Html::text("Released ");
                    body.push(&when(
                        &display,
                        &format!("privacy-hold-{key}-released"),
                        Some(at),
                    )?);
                    render(Badge {
                        kind: BadgeKind::Neutral,
                        dot: true,
                        class: "",
                        body,
                    })?
                }
            };
            let mut row = FlexRow::new(key.clone())
                .slot(
                    "id",
                    render(Mono {
                        text: &format!("#{key}"),
                    })?,
                )
                .slot(
                    "target",
                    Html::text(self.targets.get(&hold.id).map_or("", String::as_str)),
                )
                .slot("reason", Html::text(&hold.reason))
                .slot("placed", {
                    let mut v = when(
                        &display,
                        &format!("privacy-hold-{key}-placed"),
                        Some(&hold.placed_at),
                    )?;
                    v.push(&Html::text(&format!(" by {}", names.user(hold.placed_by))));
                    v
                })
                .slot("status", status);
            row.dom_id = Some(format!("privacy-hold-{key}"));
            if can_manage && hold.released_at.is_none() {
                let id = format!("privacy-hold-release-{key}");
                row.actions = render(IconButton {
                    id: &id,
                    kind: IconKind::Neutral,
                    event: "open_release",
                    name: "value",
                    value: &key,
                    ..IconButton::new("lock-open", "Release hold")
                })?;
            }
            rows.push(row);
        }
        HOLDS
            .load(
                db,
                scope,
                &mut self.columns,
                self.rows.iter().map(|hold| hold.id),
            )
            .await?;
        let mut table =
            FlexTable::new("privacy-holds", self.columns.flex_columns(), rows).pagination(
                Pagination::new("privacy-holds-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Legal holds";
        table.framed = false;
        table.actions = can_manage;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if search.is_empty() {
                "No legal holds."
            } else {
                "No holds match this search."
            })));
        }
        body.push(&render(Card {
            id: "privacy-holds-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        let cancel = || {
            render(Button {
                button_type: "button",
                event: "close_modal",
                body: Html::text("Cancel"),
                ..Button::default()
            })
        };
        let dialog = match &self.dialog {
            Some(HoldDialog::Place {
                values,
                errors,
                person,
                record,
            }) => {
                let field = |key: &str, label: &str| {
                    Field::in_form(HOLD_FORM, key)
                        .id(format!("privacy-hold-{}", key.replace('_', "-")))
                        .label(label)
                        .value(values.get(key).cloned().unwrap_or_default())
                        .errors(sentences(errors, key, label))
                };
                let mut fields = render(
                    field("target", "Hold")
                        .kind(InputKind::Select)
                        .options(vec![
                            Choice::new("Everything about a person", "person"),
                            Choice::new("One record", "record"),
                        ])
                        .required(),
                )?;
                if values.get("target").map(String::as_str) == Some("record") {
                    fields.push(&render(record.picker(
                        &self.pages.records,
                        "privacy-hold-record",
                        HOLD_FORM,
                        ("pick_hold_record", "change_hold_record"),
                        sentences(errors, "record", "Record"),
                    ))?);
                } else {
                    fields.push(&render(person.picker(
                        "privacy-hold-person-id",
                        HOLD_FORM,
                        ("pick_hold_person", "change_hold_person"),
                        sentences(errors, "person_id", "Person"),
                    ))?);
                }
                fields.push(&render(
                    field("reason", "Reason")
                        .hint("A case reference, never personal data.")
                        .required(),
                )?);
                let mut actions = cancel()?;
                actions.push(&render(Button {
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Place hold"),
                    ..Button::default()
                })?);
                let form = Form {
                    id: "privacy-hold-form",
                    event: "hold_change",
                    change: true,
                    body: fields,
                    actions,
                    ..Form::default()
                }
                .submit_event_unvalidated("place")
                .map_err(|_| Error::Internal)?;
                render(Modal {
                    id: "privacy-hold-modal",
                    title: "Place a legal hold",
                    cancel_event: "close_modal",
                    description:
                        "Erasure and retention sweeps keep what a hold names until it is released.",
                    flash: Some(flash_map(&self.flash)),
                    body: form,
                    ..Modal::default()
                })?
            }
            Some(HoldDialog::Release {
                target,
                values,
                errors,
                ..
            }) => {
                let field = Field::in_form(NOTE_FORM, "note")
                    .id("privacy-release-note")
                    .label("Why it is released")
                    .kind(InputKind::Textarea)
                    .value(values.get("note").cloned().unwrap_or_default())
                    .errors(sentences(errors, "note", "Why it is released"))
                    .required();
                let mut actions = cancel()?;
                actions.push(&render(Button {
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Release hold"),
                    ..Button::default()
                })?);
                let title = format!("Release hold on {target}");
                render(Modal {
                    id: "privacy-release-modal",
                    title: &title,
                    cancel_event: "close_modal",
                    description: "The next erasure or sweep acts on what the hold kept.",
                    flash: Some(flash_map(&self.flash)),
                    body: Form {
                        id: "privacy-release-form",
                        event: "release",
                        body: render(field)?,
                        actions,
                        ..Form::default()
                    }
                    .submit_event_unvalidated("")
                    .map_err(|_| Error::Internal)?,
                    ..Modal::default()
                })?
            }
            None => Html::EMPTY,
        };
        PageView {
            id: "privacy-holds",
            flash: if self.dialog.is_some() {
                NO_FLASH
            } else {
                flash_map(&self.flash)
            },
            header,
            body,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

// --------------------------------------------------------------- retention

fn retention_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("class", "Records"),
        BuiltinColumn::new("clock", "Clock starts"),
        BuiltinColumn::new("action", "Then"),
        BuiltinColumn::new("enabled", "Sweep"),
        BuiltinColumn::new("period", "Kept for"),
        BuiltinColumn::new("minimum", "Legal minimum"),
        BuiltinColumn::new("sweep", "Last sweep"),
    ]
}
fn days_text(days: Option<i64>) -> String {
    match days {
        None => "Not set".into(),
        Some(1) => "1 day".into(),
        Some(days) => format!("{days} days"),
    }
}
/// Read-only: each company sets its periods and legal minimums in System
/// Settings (company scope), where the settings constraint refuses a period
/// below the legal minimum.
struct Retention {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    rows: Vec<ClassView>,
    flash: Option<(StatusKind, String)>,
}
impl Retention {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            state: parse(query)?,
            // no table: the record classes the installed modules declare
            columns: KeptColumns::later(
                views.clone(),
                "base-privacy-retention",
                ListColumns::mount("privacy-retention", retention_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            rows: Vec::new(),
            flash: None,
        })
    }
    async fn event(&mut self, db: &mut Db, scope: &Scope, value: &Value) -> Result<()> {
        match value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?
        {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self
                .state
                .put_page(value.get("page").and_then(Value::as_str)),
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
            "clear-flash" => clear_flash(&mut self.flash, value),
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    async fn render(&mut self, db: &Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let display = display(&pages, client, scope).await?;
        let can_manage = effective_capabilities(&**client, scope)
            .await?
            .contains(RETENTION_MANAGE);
        let (company, mut all) = pages.privacy.retention_classes(client, scope, None).await?;
        let evidence = pages.privacy.last_evidence_sweep(client, scope).await?;
        all.retain(|c| bilibi_ui::matches_search(&self.state.search, &[c.label, c.key]));
        let page = self.state.paginate(&all);
        let counts = page.counts;
        self.rows = page.entries.to_vec();
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.key.to_owned());
        }
        let company_name = match company {
            Some(id) => pages
                .parties
                .organisation_name(&**client, scope, id)
                .await?
                .map(|named| named.name),
            None => None,
        };
        let settings_href = company.map(|id| format!("/system/settings?company={}", id.get()));
        let actions = match (&settings_href, can_manage) {
            (Some(href), true) => render(Button {
                href,
                id: "privacy-retention-settings",
                body: Html::text("Change in System Settings"),
                ..Button::default()
            })?,
            _ => Html::EMPTY,
        };
        let subtitle = match &company_name {
            Some(name) => format!("What {name} keeps of each kind of record, and when the sweep acts. Records that belong to no one company follow the primary company. Legal holds keep what they name."),
            None => "This tenant has no primary company yet, so no record class is swept.".to_owned(),
        };
        let header = render(Header {
            title: Html::text("Retention"),
            subtitle: &subtitle,
            actions,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let mut body = render(FilterToolbar::new(
            "privacy-retention-filters",
            vec![ToolbarControl::search(
                "privacy-retention-search",
                "search",
                "Search record classes",
                &form["search"],
                "Search by records or key...",
            )],
        ))?;
        let mut rows = Vec::with_capacity(self.rows.len());
        for class in &self.rows {
            let action = match class.action {
                RetentionAction::Purge => "Purge",
                RetentionAction::Anonymise => "Anonymise",
            };
            let enabled = if class.enabled && class.period_days.is_some() {
                render(Badge::status(BadgeKind::Success, "On"))?
            } else if class.enabled {
                render(Badge::status(BadgeKind::Warning, "On, no period"))?
            } else {
                Html::text("Off")
            };
            let sweep = match &class.last_sweep {
                Some(sweep) => {
                    let at = sweep.finished_at.as_deref().unwrap_or(&sweep.started_at);
                    let mut v = when(
                        &display,
                        &format!("privacy-sweep-{}-at", class.key),
                        Some(at),
                    )?;
                    v.push(&Html::text(&if sweep.finished_at.is_some() {
                        format!(": {} acted on, {} kept by holds", sweep.acted, sweep.kept)
                    } else {
                        ": stopped before it finished".to_owned()
                    }));
                    v
                }
                None => Html::text("Not swept yet"),
            };
            let minimum = match (class.legal_minimum_days, class.floor_days) {
                (Some(days), _) => days_text(Some(days)),
                (None, Some(floor)) => format!("{} (by law)", days_text(Some(i64::from(floor)))),
                (None, None) => "None set".into(),
            };
            let mut row = FlexRow::new(class.key.to_owned())
                .slot("class", Html::text(class.label))
                .slot("clock", Html::text(class.clock_start))
                .slot("action", Html::text(action))
                .slot("enabled", enabled)
                .slot("period", Html::text(&days_text(class.period_days)))
                .slot("minimum", Html::text(&minimum))
                .slot("sweep", sweep);
            row.dom_id = Some(format!(
                "privacy-retention-{}",
                class.key.replace(['/', '.'], "-")
            ));
            rows.push(row);
        }
        let mut table =
            FlexTable::new("privacy-retention", self.columns.flex_columns(), rows).pagination(
                Pagination::new("privacy-retention-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Record classes";
        table.framed = false;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.state.search.trim().is_empty() {
                    "No records here have a retention period."
                } else {
                    "No record classes match this search."
                },
            )));
        }
        body.push(&render(Card {
            id: "privacy-retention-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        body.push(&render(SectionHeading {
            title: "Audit evidence",
            id: "privacy-retention-evidence",
            description: if evidence.is_some() {
                "Audit evidence is kept for its legal minimum."
            } else {
                "Audit evidence kept for its legal minimum is erased by the same sweep once the minimum has passed."
            },
            ..SectionHeading::default()
        })?);
        if let Some(sweep) = evidence {
            let mut value = when(
                &display,
                "privacy-evidence-erased-at",
                sweep.finished_at.as_deref().or(Some(&sweep.started_at)),
            )?;
            value.push(&Html::text(&format!(" ({} records)", sweep.acted)));
            body.push(&render(Facts {
                id: "privacy-evidence-facts",
                items: vec![Fact {
                    title: "Last erased",
                    id: "privacy-evidence-last-erased",
                    value,
                }],
            })?);
        }
        PageView {
            id: "privacy-retention",
            flash: flash_map(&self.flash),
            header,
            body,
            dialog: Html::EMPTY,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

// --------------------------------------------------------------- the pages

enum State {
    Requests(Requests),
    Request(Box<RequestPage>),
    Holds(Holds),
    Retention(Retention),
}
impl State {
    fn build(
        pages: &Pages,
        operation: &str,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        Ok(match operation {
            "requests" => Self::Requests(Requests::new(pages.clone(), query)?),
            "request" => {
                let id = path
                    .get("id")
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::NotFound)?;
                Self::Request(Box::new(RequestPage::new(pages.clone(), id)?))
            }
            "holds" => Self::Holds(Holds::new(pages.clone(), query)?),
            "retention" => Self::Retention(Retention::new(pages.clone(), query)?),
            _ => return Err(Error::NotFound),
        })
    }
    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        match self {
            Self::Requests(page) => page.render(db, scope).await,
            Self::Request(page) => page.render(db, scope).await,
            Self::Holds(page) => page.render(db, scope).await,
            Self::Retention(page) => page.render(db, scope).await,
        }
    }
}
impl LiveState<Scope, Error> for State {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match self {
                Self::Requests(page) => page.rows_changed = true,
                Self::Request(page) => page.rows_changed = true,
                Self::Holds(page) => page.rows_changed = true,
                Self::Retention(page) => page.rows_changed = true,
            }
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => match self {
                    Self::Requests(page) => page.state = parse(values)?,
                    Self::Holds(page) => page.state = parse(values)?,
                    Self::Retention(page) => page.state = parse(values)?,
                    Self::Request(_) => {}
                },
                LiveInput::Event(value) => match self {
                    Self::Requests(page) => {
                        page.event(request.db, request.scope, request.credential, value)
                            .await?
                    }
                    Self::Request(page) => {
                        page.event(request.db, request.scope, request.credential, value)
                            .await?
                    }
                    Self::Holds(page) => {
                        page.event(request.db, request.scope, request.credential, value)
                            .await?
                    }
                    Self::Retention(page) => page.event(request.db, request.scope, value).await?,
                },
            }
            if let Self::Requests(page) = self {
                if let Some((path, message)) = page.redirect.take() {
                    return Ok(LiveBody {
                        redirect: Some(path),
                        flash: Some((StatusKind::Success, message)),
                        ..LiveBody::default()
                    });
                }
            }
            let html = self.render(request.db, request.scope).await?;
            let (query, rows) = match self {
                Self::Requests(page) => (page.state.to_params(), page.rows.len()),
                Self::Holds(page) => (page.state.to_params(), page.rows.len()),
                Self::Retention(page) => (page.state.to_params(), page.rows.len()),
                Self::Request(page) => (HashMap::new(), page.rows.len()),
            };
            Ok(LiveBody {
                html,
                query,
                rows,
                ..LiveBody::default()
            })
        })
    }
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const REQUESTS_DESCRIPTION: &str =
    "Access, portability and erasure requests, answered in every store.";
/// The line under the page title, shared with `Page::description` so page search matches it.
const HOLDS_DESCRIPTION: &str = "People and records that erasure and retention must keep.";
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "requests" => Some(REQUESTS_DESCRIPTION),
            "holds" => Some(HOLDS_DESCRIPTION),
            _ => None,
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "requests" => Some("Data-subject requests"),
            "request" => Some("Data-subject request"),
            "holds" => Some("Legal holds"),
            "retention" => Some("Retention"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = State::build(self, request.operation, request.path, request.query)?;
            let html = state.render(request.db, scope).await?;
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(State::build(
                self,
                request.operation,
                request.path,
                request.query,
            )?);
            Ok(Some(state))
        })
    }
}

/// `/privacy/requests/{id}/document`: the export bundle or the certificate,
/// read through Artifacts so the download is audited.
pub(crate) struct Documents {
    pub privacy: Arc<Privacy>,
}
impl Download<Scope, Error> for Documents {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            let id = request
                .path
                .get("id")
                .and_then(|id| id.parse::<i64>().ok())
                .filter(|id| *id > 0)
                .ok_or(Error::NotFound)?;
            let reason = request.query.get("reason").map(String::as_str);
            let (content_type, bytes, name) = self
                .privacy
                .request_document(request.db, request.scope, id, reason)
                .await?;
            Ok(FileBody::attachment(bytes, &content_type, &name))
        })
    }
}
