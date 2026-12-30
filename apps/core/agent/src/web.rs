//! The person-facing pages (E4): device consent at `/oauth/device`, client
//! consent at `/oauth/authorize` and AI Connect at
//! `/settings/ai-connections`.
//! Opening a link never approves anything: only an explicit submit decides,
//! approval records a non-expiring connection. The host proves the session before any adapter call and
//! `AgentAccess` keeps the self-service gate; this file owns only page state.
mod authorize;
mod connections;
mod receipt;
mod review;

use crate::{
    connect_log::{self, Trail, Who},
    device_page::{DevicePage, DEVICE_TITLE},
    setup_prompt,
    tenant_switch_ui::{clear_flash, flash_map, Flash},
    AgentAccess, AuthorizationRequest, AuthorizeParams, ConnectionSummary, OAuthError,
};
use askama::Template;
use authorize::AuthorizePage;
use bilibi_agent_api::{
    mcp,
    plans::{PlanAuthority, PlanIdentity, Plans},
    BrowserReview, Reviews,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_locale::Locales;
use bilibi_settings::Settings;
use bilibi_system_instance::Instance;
use bilibi_tenancy::{ClientIdentity, ProofFuture, Scope, SelfReport};
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageChrome, PageFuture, PageRequest,
    },
    params, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Choice, CommitStates,
    CommitStatus, EmptyState, FlashMap, FlexRow, FlexTable, Html, IconButton, InlineEdit,
    InlineField, ListColumns, RadioGroup, StatusKind, TableEmpty, Toggle,
};
use connections::ConnectionsPage;
pub(crate) use review::BrowserReviewPage;
use review::{oauth_error, review_error, BrowserReviewAuthority};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::SystemTime,
};
use tokio_postgres::GenericClient;

bilibi_table_columns::table_columns! { "core/agent",
    static CONNECTIONS = bilibi_table_columns::TableColumns::new("core_agent_connections")
        .references(&[("person_id", "persons")])
        .shown(&[
            ("agent_id", "agent"),
            ("display_label", "agent"),
            ("permission_level", "permission"),
            ("end_reason", "status"),
        ]);
}

/// `core/agent.pages`: one adapter for the three routes; the operation
/// names the page. Every field is shared by the mounted states.
#[derive(Clone)]
pub struct Pages {
    pub access: Arc<AgentAccess>,
    /// Where each account's arrangement of a list is kept.
    pub views: Arc<bilibi_grid::PageViews>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    /// Reads the stored role and address for connection setup guidance.
    pub settings: Arc<Settings>,
    /// `APP_ORIGIN`, the OAuth issuer; the MCP resource is `{origin}/mcp`.
    /// Never the request's Host header.
    pub origin: String,
    /// The person's own agent requests, for the AI tag's activity and last use.
    pub integration: Arc<bilibi_integration::Integration>,
    /// Names a called operation in words ("Read a company") for that activity.
    pub registry: Arc<bilibi_agent_api::Registry>,
    pub plans: Arc<Plans>,
    pub reviews: Arc<Reviews>,
    pub step_up: Arc<bilibi_step_up::StepUp>,
    /// Names the records an agent request operated on, with the reader's own
    /// access, for that activity.
    pub records: Arc<bilibi_records::Records>,
}
impl Pages {
    pub(crate) async fn display(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<DisplayContext> {
        let locale = self.locales.resolve(client, scope, None).await?.locale;
        self.display.display(client, scope, None, locale).await
    }
    fn resource(&self) -> String {
        format!("{}/mcp", self.origin)
    }
}
type State = Box<dyn LiveState<Scope, Error>>;
impl Page<Scope, Error> for Pages {
    fn chrome(&self, operation: &str) -> PageChrome {
        match operation {
            "device" | "authorize" | "confirm" => PageChrome::StandaloneReview,
            _ => PageChrome::Workspace,
        }
    }
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "connections" => &["connect ai", "ai bot", "mcp"],
            "reviews" => &["pending reviews", "ai approvals", "review entries"],
            "chat_list" => &["ask ai", "bot chat"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "connections" => Some("My settings"),
            "reviews" => Some("AI reviews"),
            "review" => Some("Review entries"),
            "confirm" => Some(crate::confirm_page::CONFIRM_TITLE),
            "chat_list" | "chat_detail" => Some("AI Chat"),
            "device" => Some(DEVICE_TITLE),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let html = match request.operation {
                "device" => {
                    let page =
                        DevicePage::open(request.db, self.clone(), request.query, scope).await?;
                    page.record_shown(request.db, scope).await?;
                    page.view(request.db, scope).await?
                }
                "authorize" => {
                    let page =
                        AuthorizePage::new(request.db, self.clone(), request.query, scope).await?;
                    page.record_shown(request.db, scope).await?;
                    page.view(request.db, scope).await?
                }
                "connections" => {
                    ConnectionsPage::new(self.clone(), None)?
                        .view(request.db, scope)
                        .await?
                }
                "reviews" => {
                    crate::reviews_ui::ReviewsListPage::new(self.clone(), request.query)?
                        .view(request.db, scope)
                        .await?
                }
                "review" => {
                    BrowserReviewPage::new(self.clone(), request.path)?
                        .view(request.db, scope)
                        .await?
                }
                "confirm" => {
                    crate::confirm_page::ConfirmPage::new(self.clone(), request.path)?
                        .view(request.db, scope)
                        .await?
                }
                "ai_status" => {
                    crate::ai_status::AiStatus::new(self.clone(), None)
                        .view(request.db, scope)
                        .await?
                }
                "chat_list" => {
                    crate::chat_web::ChatListPage::new(
                        self.clone(),
                        request.query,
                        None,
                        request.framed,
                    )?
                    .view(request.db, scope)
                    .await?
                }
                "chat_detail" => {
                    crate::chat_web::ChatDetailPage::new(
                        self.clone(),
                        request.path,
                        request.query,
                        None,
                        request.framed,
                    )?
                    .view(request.db, scope)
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
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let state: State = match request.operation {
                "device" => Box::new(
                    DevicePage::open(request.db, self.clone(), request.query, scope).await?,
                ),
                "authorize" => Box::new(
                    AuthorizePage::new(request.db, self.clone(), request.query, scope).await?,
                ),
                "connections" => Box::new(ConnectionsPage::new(self.clone(), Some(scope.clone()))?),
                "reviews" => Box::new(crate::reviews_ui::ReviewsListPage::new(
                    self.clone(),
                    request.query,
                )?),
                "review" => Box::new(BrowserReviewPage::new(self.clone(), request.path)?),
                "confirm" => Box::new(crate::confirm_page::ConfirmPage::new(
                    self.clone(),
                    request.path,
                )?),
                "ai_status" => Box::new(crate::ai_status::AiStatus::new(
                    self.clone(),
                    Some(scope.clone()),
                )),
                "chat_list" => Box::new(crate::chat_web::ChatListPage::new(
                    self.clone(),
                    request.query,
                    Some(scope.clone()),
                    request.framed,
                )?),
                "chat_detail" => Box::new(crate::chat_web::ChatDetailPage::new(
                    self.clone(),
                    request.path,
                    request.query,
                    Some(scope.clone()),
                    request.framed,
                )?),
                _ => return Err(Error::NotFound),
            };
            Ok(Some(state))
        })
    }
}

/// One rendered instant, the `<.datetime>` contract
/// (`templates/datetime.html`): both server-decidable texts travel with the
/// element so the shell's display-mode control can swap them later.
pub struct Instant {
    pub id: String,
    pub iso: String,
    pub text: String,
    pub company: String,
    pub utc: String,
    pub mode: &'static str,
}
pub(crate) fn instant(
    display: &DisplayContext,
    id: impl Into<String>,
    at: SystemTime,
) -> Result<Instant> {
    let timestamp = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    let rendered = display.render(timestamp, Format::DateTime, Precision::Minute);
    Ok(Instant {
        id: id.into(),
        iso: rendered.iso,
        text: rendered.text,
        company: rendered.company,
        utc: rendered.utc,
        mode: rendered.mode.as_str(),
    })
}

/// A storage failure stays an error for the host; every OAuth refusal becomes
/// page copy.
pub(crate) fn refusal(error: OAuthError) -> Result<OAuthError> {
    match error {
        OAuthError::Other(error) => Err(error),
        other => Ok(other),
    }
}
// Only the choice is accepted; the reviewed connection IDs stay on the server.
pub(crate) fn replacement(fields: &BTreeMap<String, Value>, has_matches: bool) -> Option<bool> {
    if fields
        .keys()
        .any(|key| key != "type" && key != "replacement")
    {
        return None;
    }
    match fields.get("replacement").and_then(Value::as_str) {
        Some("replace") if has_matches => Some(true),
        Some("keep") if has_matches => Some(false),
        None if !has_matches => Some(false),
        _ => None,
    }
}
pub(crate) struct DuplicateView {
    pub(crate) name: String,
    pub(crate) permission: &'static str,
    pub(crate) approved_from: String,
    pub(crate) approved: Instant,
    pub(crate) last_used: String,
}
pub(crate) async fn duplicates(
    db: &Db,
    pages: &Pages,
    scope: &Scope,
    name: &str,
) -> Result<Vec<ConnectionSummary>> {
    match pages.access.list_connections(db, scope).await {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter(|r| r.agent_id == name && r.revoked_at.is_none())
            .collect()),
        Err(error) => {
            refusal(error)?;
            Ok(Vec::new())
        }
    }
}
pub(crate) async fn duplicate_views(
    db: &Db,
    pages: &Pages,
    scope: &Scope,
    rows: &[ConnectionSummary],
    display: &DisplayContext,
) -> Result<Vec<DuplicateView>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let client = db.get().await?;
    let uses = pages
        .integration
        .own_agent_last_use(&**client, scope)
        .await?;
    let now = SystemTime::now();
    rows.iter()
        .map(|row| {
            Ok(DuplicateView {
                name: row.agent_id.clone(),
                permission: row.stored_permission.label(),
                approved_from: row.approved_client.clone(),
                approved: instant(
                    display,
                    format!("duplicate-approved-{}", row.id),
                    row.created_at,
                )?,
                last_used: uses
                    .get(&row.id.to_string())
                    .map(|at| format!("Last used {}", crate::ai_status::ago(*at, now)))
                    .unwrap_or_else(|| "Never used".to_owned()),
            })
        })
        .collect()
}
pub(crate) fn replacement_choice(_duplicates: &[DuplicateView]) -> RadioGroup {
    RadioGroup::new(
        "replacement",
        "replacement",
        vec![
            Choice::new("Replace existing connections", "replace"),
            Choice::new("Keep both", "keep"),
        ],
    )
    .label("Existing connections")
    .value("replace")
}
/// Who the approval is made as: the account and the tenant, which the card
/// states as facts so a link opened from a message shows whose access it asks for.
pub(crate) fn approver(scope: &Scope) -> String {
    if scope.email.is_empty() || scope.email == scope.user_name {
        scope.user_name.clone()
    } else {
        format!("{} · {}", scope.user_name, scope.email)
    }
}
/// What approving gives, in the card's own words. A replacement keeps the
/// lowest permission the person had left a replaced connection at.
pub(crate) fn can_do(duplicates: &[ConnectionSummary]) -> String {
    let kept = duplicates
        .iter()
        .map(|row| row.stored_permission)
        .min()
        .filter(|level| *level < bilibi_tenancy::AgentPermission::Full);
    match kept {
        Some(level) => format!(
            "A replacement keeps the lowest permission it replaces: {}. A second connection can do what you can do. Change either in AI Connect.",
            level.label()
        ),
        None => "This app can do what you can do. Change that in AI Connect.".to_owned(),
    }
}
pub(crate) fn html<T: Template>(template: T) -> Result<String> {
    template.render().map_err(|_| Error::Internal)
}
pub(crate) fn only(query: &HashMap<String, String>, allowed: &[&str]) -> Result<()> {
    if query.keys().all(|key| allowed.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}
