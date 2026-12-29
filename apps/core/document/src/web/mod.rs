//! Pages and downloads: the document list, a document's record page,
//! a revision's file and the CSV
//! export. Reads use the `Documents` facade; every write calls an operation
//! contract through `PageContracts` (declared in `PageWrites`), except
//! receiving a file, which stores it with `store_file`, and closing a dialog,
//! which discards the file it stored with `discard_files` (listed page-write
//! gaps, as Bulk data's receive). The shapes follow Core Person's list and record pages.
mod customers;
mod dialog;
mod export;
mod list;
mod panel;
mod portal;
mod record;
mod reminder;
mod sharing;

pub use export::Files;
pub use portal::{PortalFiles, PortalPages, PORTAL, PORTAL_FILES};

use crate::{Documents, Filter};
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Mode, Precision};
use bilibi_module_registry::Services;
use bilibi_party_ids::OrganisationId;
use bilibi_picklists::PickLists;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_records::Records;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, ActionLink, Alert, Button, ButtonVariant, Choice, EmptyState, Html, StatusKind,
};
use jiff::{civil::Date, Timestamp};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};

pub const SERVICE: &str = "core/document.pages";
pub const FILES: &str = "core/document.files";
/// The list's path.
pub const INDEX: &str = "/documents";

/// A document's record page.
pub fn path(id: i64) -> String {
    format!("{INDEX}/{id}")
}
/// Where a revision's file downloads.
pub fn file_path(id: i64, revision: i32) -> String {
    format!("{INDEX}/{id}/revisions/{revision}/file")
}
/// Where a revision's file shows in place, behind the download's authority.
pub fn preview_path(id: i64, revision: i32) -> String {
    format!("{INDEX}/{id}/revisions/{revision}/preview")
}
pub struct Pages {
    pub documents: Arc<Documents>,
    pub views: Arc<bilibi_grid::PageViews>,
    pub users: Arc<bilibi_user::UserService>,
    pub records: Arc<Records>,
    pub picklists: Arc<PickLists>,
    pub contracts: Arc<PageContracts>,
    pub directory: Arc<PrincipalDirectory>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}
impl Pages {
    pub fn new(s: &Services) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            documents: s.get(crate::SERVICE)?,
            views: s.get(bilibi_grid::PAGE_VIEWS)?,
            users: s.get("core/user.accounts")?,
            records: s.get(bilibi_records::SERVICE)?,
            picklists: s.get(bilibi_picklists::SERVICE)?,
            contracts: s.get(bilibi_agent_api::page::SERVICE)?,
            directory: s.get("base/principal_directory.directory")?,
            display: s.get("base/datetime.display")?,
            locales: s.get("base/locale.locales")?,
        })
    }
    fn shared(&self) -> Self {
        Self {
            documents: self.documents.clone(),
            views: self.views.clone(),
            users: self.users.clone(),
            records: self.records.clone(),
            picklists: self.picklists.clone(),
            contracts: self.contracts.clone(),
            directory: self.directory.clone(),
            display: self.display.clone(),
            locales: self.locales.clone(),
        }
    }
    async fn related_revision_choices(
        &self,
        db: &Db,
        scope: &Scope,
        document: i64,
    ) -> Result<Option<Vec<Choice>>> {
        let revisions = match self.documents.revisions(db, scope, document).await {
            Ok(revisions) => revisions,
            Err(Error::NotFound | Error::Forbidden) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(
            revisions
                .into_iter()
                .map(|revision| {
                    let number = revision.revision;
                    let label = match revision.label {
                        Some(label) => format!("Revision {number} — {label}"),
                        None => format!("Revision {number}"),
                    };
                    Choice::new(label, revision.id.to_string())
                })
                .collect(),
        ))
    }
    fn call<'a>(
        &self,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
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
    /// Submits a contract for a page event; a refusal is what the page says.
    async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
        failed: &str,
    ) -> Result<std::result::Result<Value, Refusal>> {
        let call = self.call(scope, credential, event, contract);
        match self.contracts.submit(db, &call, input).await {
            Ok(value) => Ok(Ok(value)),
            Err(error) => Ok(Err(refusal(error, failed)?)),
        }
    }
    /// The reader's display context: their clock mode, zone and language.
    async fn clock(&self, db: &Db, scope: &Scope) -> Result<Clock> {
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        Ok(Clock(
            self.display.display(&**client, scope, None, locale).await?,
        ))
    }
    /// Today where a filing company works, which decides whether its document
    /// has expired in every display mode.
    async fn filing_today(&self, db: &Db, scope: &Scope, company: i64) -> Result<Date> {
        let client = db.get().await?;
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        bilibi_datetime::company_today(&**client, scope, Some(company)).await
    }
    /// Account names for the ids given, in one directory read.
    async fn names(&self, db: &Db, scope: &Scope, users: &[i64]) -> Result<HashMap<i64, String>> {
        let principals: Vec<PrincipalRef> = users
            .iter()
            .filter_map(|id| PrincipalRef::new(PrincipalKind::User, *id).ok())
            .collect();
        if principals.is_empty() {
            return Ok(HashMap::new());
        }
        let client = db.get().await?;
        let ranked = self
            .directory
            .rank(&**client, scope, &principals, &Query::default())
            .await
            .map_err(|_| Error::Internal)?;
        Ok(principals
            .iter()
            .map(|p| (p.id(), ranked.label(*p)))
            .collect())
    }
    /// A pick-list's choices in the reader's language.
    async fn choices(
        &self,
        db: &Db,
        scope: &Scope,
        list: &str,
        parent: Option<&str>,
    ) -> Result<Vec<bilibi_ui::Choice>> {
        let client = db.get().await?;
        self.picklists.choices(&**client, scope, list, parent).await
    }
    /// Whether the signed-in reader can open `/users` to assign a desk.
    pub(crate) async fn can_manage_desks(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        Ok(
            bilibi_authz::holds_proof(&**client, scope, bilibi_user::DESK_MANAGE).await?
                && bilibi_authz::holds_proof(&**client, scope, bilibi_user::LIST).await?,
        )
    }
    /// How a stored code shows: its label, marked when retired.
    async fn label(
        &self,
        db: &Db,
        scope: &Scope,
        list: &str,
        code: Option<&str>,
    ) -> Result<String> {
        let Some(code) = code else {
            return Ok(String::new());
        };
        let client = db.get().await?;
        let label = self.picklists.label(&**client, scope, list, code).await?;
        Ok(stored_label(code, label.as_ref()))
    }
}

fn stored_label(code: &str, label: Option<&bilibi_picklists::Label>) -> String {
    match label {
        Some(label) if label.retired => format!("{} (retired)", label.text),
        Some(label) => label.text.clone(),
        None => code.to_owned(),
    }
}

/// How the reader sees dates and instants.
pub(crate) struct Clock(DisplayContext);
impl Clock {
    pub fn mode(&self) -> Mode {
        self.0.mode
    }
    /// Uses a validated browser zone when the display mode is `Local`.
    pub fn with_browser_zone(mut self, zone: Option<&str>) -> Self {
        if self.0.mode == Mode::Local {
            if let Some(zone) = zone.filter(|zone| bilibi_datetime::valid_timezone(zone)) {
                self.0.timezone = zone.to_owned();
            }
        }
        self
    }
    pub fn date(&self, date: Date) -> String {
        self.0.render_date(date)
    }
    pub fn timestamp(&self, at: Timestamp) -> String {
        self.0.render(at, Format::DateTime, Precision::Minute).text
    }
    pub fn html(&self, id: &str, at: Timestamp) -> Result<Html> {
        render(bilibi_ui::flex_table::InstantView {
            id,
            instant: &self.instant(at),
        })
    }
    /// The shared typed instant for a table cell.
    pub fn instant(&self, at: Timestamp) -> bilibi_ui::flex_table::Instant {
        let r = self.0.render(at, Format::DateTime, Precision::Minute);
        bilibi_ui::flex_table::Instant::new(&r.iso, &r.text, &r.company, &r.utc, r.mode.as_str())
    }
}

/// The zone the list page asks the browser for, once per mount, so local-mode
/// CSV exports follow the time zone shown in the top bar.
#[derive(Clone, Default)]
pub(crate) struct BrowserZone {
    pub zone: Option<String>,
    request: String,
}
impl BrowserZone {
    pub fn new() -> Self {
        Self {
            zone: None,
            request: uuid::Uuid::new_v4().to_string(),
        }
    }
    /// The `browser_timezone` event's zone, when valid.
    pub fn accept(&mut self, value: &Value) {
        self.zone = value["timezone"]
            .as_str()
            .filter(|zone| bilibi_datetime::valid_timezone(zone))
            .map(str::to_owned);
    }
    /// The request id the hook reports for, empty once it has.
    pub fn request(&self) -> &str {
        if self.zone.is_none() {
            &self.request
        } else {
            ""
        }
    }
}

/// A byte count as people read it.
pub(crate) fn size(bytes: i64) -> String {
    const KIB: f64 = 1024.0;
    let bytes = bytes.max(0) as f64;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < KIB * KIB {
        format!("{:.0} KB", bytes / KIB)
    } else {
        format!("{:.1} MB", bytes / (KIB * KIB))
    }
}

#[derive(Template)]
#[template(path = "documents_region.html")]
pub(crate) struct Region<'a> {
    pub id: &'a str,
    pub target: bool,
    pub timezone_request: Option<&'a str>,
    pub body: Html,
}

pub(crate) fn render(template: impl Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}

pub(crate) fn event(value: &Value) -> Result<&str> {
    value
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)
}

/// What a refused contract call says on the page. `Unauthorized` and a
/// step-up request go back to the host unchanged.
pub(crate) enum Refusal {
    Fields(std::collections::BTreeMap<String, Vec<String>>),
    Message(String),
}
impl Refusal {
    /// Every reason as one sentence, for a flash or notice.
    pub fn text(self) -> String {
        match self {
            Self::Message(message) => message,
            Self::Fields(fields) => fields.into_values().flatten().collect::<Vec<_>>().join(" "),
        }
    }
}
pub(crate) fn refusal(error: bilibi_agent_api::Error, failed: &str) -> Result<Refusal> {
    use bilibi_agent_api::Error as E;
    Ok(match error {
        E::Backend(error @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
            return Err(error);
        }
        E::Forbidden | E::Backend(Error::Forbidden) => {
            Refusal::Message(bilibi_ui::forbidden("change this document"))
        }
        E::Backend(Error::Conflict | Error::Stale { .. }) | E::PlanRejected(_) => {
            Refusal::Message(bilibi_ui::stale_record().into())
        }
        E::NotFound => Refusal::Message("The document could not be found.".into()),
        E::InvalidInput(fields) => Refusal::Fields(fields),
        _ => Refusal::Message(failed.into()),
    })
}

/// Upfront notice when a manager has no desk and cannot file documents yet.
pub(crate) fn no_desk_alert(id: &str, can_manage_desks: bool) -> Result<Html> {
    let mut body = Html::text(if can_manage_desks {
        "Documents cannot be added yet because your account has no desk. "
    } else {
        crate::model::NO_DESK
    });
    if can_manage_desks {
        body.push(&render(ActionLink {
            id: &format!("{id}-users"),
            href: "/users",
            body: Html::text("Open Users"),
            ..ActionLink::default()
        })?);
        body.push(&Html::text(" to assign a desk in a company."));
    }
    render(Alert {
        id,
        kind: StatusKind::Info,
        body,
        ..Alert::default()
    })
}

/// Unfiltered empty state on `/documents` when a manager has no desk yet.
pub(crate) fn no_desk_empty(can_manage_desks: bool) -> Result<EmptyState> {
    if can_manage_desks {
        Ok(EmptyState::missing(
            "No documents yet",
            "Documents cannot be added yet because your account has no desk. Open Users to assign a desk in a company.",
        )
        .action(render(Button {
            id: "documents-setup-desk",
            href: "/users",
            variant: ButtonVariant::Primary,
            body: Html::text("Open Users"),
            ..Button::default()
        })?))
    } else {
        Ok(EmptyState::missing(
            "No documents yet",
            crate::model::NO_DESK,
        ))
    }
}

/// The flash text for a facade refusal while receiving a file.
pub(crate) fn store_refusal(error: crate::WriteError) -> Result<String> {
    use crate::WriteError as W;
    Ok(match error {
        W::Invalid(errors) => errors
            .into_iter()
            .map(|e| bilibi_ui::error_sentence("File", &e.message))
            .collect::<Vec<_>>()
            .join(" "),
        W::Forbidden | W::Access(Error::Forbidden) => bilibi_ui::forbidden("upload documents"),
        W::Access(error @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
            return Err(error);
        }
        W::Access(Error::Refused(message)) => message,
        W::Access(error) => return Err(error),
        error => error.to_string(),
    })
}

fn record_id(request: &PageRequest<'_, Scope>) -> Result<i64> {
    request
        .path
        .get("id")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or(Error::NotFound)
}

impl Page<Scope, Error> for Pages {
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "list" => &["upload document", "add document", "files"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "list" | "detail" => Some("Documents"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = self.state(&mut request, scope).await?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            // The detail page is titled by the document it shows.
            let title = if request.operation == "detail" {
                let document = self
                    .documents
                    .get(request.db, scope, record_id(&request)?)
                    .await?;
                Some(document.name)
            } else {
                None
            };
            Ok(PageBody {
                html: body.html,
                live: true,
                title,
            })
        })
    }
    fn mount<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            Ok(Some(self.state(&mut request, scope).await?))
        })
    }
}
impl Pages {
    async fn state(
        &self,
        request: &mut PageRequest<'_, Scope>,
        scope: &Scope,
    ) -> Result<Box<dyn LiveState<Scope, Error>>> {
        Ok(match request.operation {
            "list" => Box::new(
                list::Index::new(
                    request.db,
                    self.shared(),
                    scope,
                    request.query,
                    request.framed,
                )
                .await?,
            ),
            "detail" => Box::new(
                record::Detail::new(
                    request.db,
                    self.shared(),
                    scope,
                    record_id(request)?,
                    request.framed,
                )
                .await?,
            ),
            "company_panel" | "person_panel" | "record_panel" => {
                Box::new(panel::Panel::new(request.db, self.shared(), scope, request).await?)
            }
            _ => return Err(Error::NotFound),
        })
    }
}

/// The list's filters as the address carries them, for the list and its
/// export: `search`, `category`, `type`, `status`, `show` (`favourites` or
/// `following`) and `related=<kind>:<id>`.
pub(crate) fn filter_of(query: &HashMap<String, String>) -> Filter {
    let code = |key: &str| {
        query
            .get(key)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty() && *v != "all" && v.len() <= 64)
            .map(str::to_owned)
    };
    Filter {
        search: query
            .get("search")
            .map(|s| s.trim().chars().take(200).collect())
            .unwrap_or_default(),
        category: code("category"),
        document_type: code("type"),
        status: code("status"),
        expiry: query
            .get("expiry")
            .and_then(|v| crate::ExpiryFilter::parse(v.trim())),
        related: related_of(query),
        marked: query
            .get("show")
            .and_then(|v| crate::MarkFilter::parse(v.trim())),
        retention_due: query.get("show").is_some_and(|v| v == "retention_due"),
        ..Filter::default()
    }
}
/// `related=<kind>:<id>` narrows to one record's documents.
pub(crate) fn related_of(query: &HashMap<String, String>) -> Option<crate::Reference> {
    let (kind, id) = query.get("related")?.split_once(':')?;
    (!kind.is_empty() && !id.is_empty() && kind.len() <= 100 && id.len() <= 64)
        .then(|| crate::Reference::new(kind, id))
}
