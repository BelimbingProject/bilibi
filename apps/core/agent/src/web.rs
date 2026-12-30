//! The person-facing pages (E4): device consent at `/oauth/device`, client
//! consent at `/oauth/authorize` and AI Connect at
//! `/settings/ai-connections`.
//! Opening a link never approves anything: only an explicit submit decides,
//! approval records a non-expiring connection. The host proves the session before any adapter call and
//! `AgentAccess` keeps the self-service gate; this file owns only page state.
mod receipt;

use crate::{
    connect_log::{self, Trail, Who},
    device_page::{DevicePage, DEVICE_TITLE},
    setup_prompt,
    tenant_switch_ui::{clear_flash, flash_map, Flash},
    AgentAccess, AuthorizationRequest, AuthorizeParams, ConnectionSummary, OAuthError,
};
use askama::Template;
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

pub(crate) struct BrowserReviewPage {
    pages: Pages,
    review: String,
    /// The App frame this card answers. The review page uses `review-card`;
    /// the chat page uses one id per open review.
    frame: String,
}

impl BrowserReviewPage {
    fn new(pages: Pages, path: &HashMap<String, String>) -> Result<Self> {
        let review = path
            .get("review")
            .filter(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            })
            .cloned()
            .ok_or(Error::NotFound)?;
        Ok(Self {
            pages,
            review,
            frame: "review-card".into(),
        })
    }

    /// A review card drawn on the chat page, answered through that page.
    pub(crate) fn for_frame(pages: Pages, review: String, frame: String) -> Self {
        Self {
            pages,
            review,
            frame,
        }
    }

    async fn html(&self, db: &mut Db, scope: &Scope, review: &BrowserReview) -> Result<String> {
        let mut open = review.pending();
        let mut tenant_off = false;
        if open {
            match self
                .pages
                .access
                .review_claims(db, scope, review.connection, review.tenant, review.user)
                .await
            {
                Ok(_) => {}
                Err(OAuthError::TenantOff) => {
                    open = false;
                    tenant_off = true;
                }
                Err(OAuthError::InvalidGrant) => open = false,
                Err(error) => return Err(oauth_error(error)),
            }
        } else if review.status == "cancelled" && review.cancelled_by_tenant_switch {
            tenant_off = !self
                .pages
                .access
                .tenant_ai_enabled(db, review.tenant)
                .await?;
        }
        let receipt = if review.pending() {
            Html::EMPTY
        } else {
            Box::pin(
                self.pages
                    .review_receipt(db, scope, Some(&self.review), None),
            )
            .await?
        };
        self.render(review, open, tenant_off, receipt)
    }

    fn render(
        &self,
        review: &BrowserReview,
        open: bool,
        tenant_off: bool,
        receipt: Html,
    ) -> Result<String> {
        let content = if open {
            let src = bilibi_ui::Assets::url("/assets/review-entries-v1.html");
            Html::render(&bilibi_ui::AppFrame {
                id: &self.frame,
                src,
                title: "Review entries",
            })
            .map_err(|_| Error::Internal)?
        } else if !receipt.is_empty() {
            receipt
        } else {
            let (title, reason) = if tenant_off {
                (
                    "AI Connect is off",
                    crate::tenant_switch::TENANT_OFF_REVIEW_PAGE_MESSAGE,
                )
            } else {
                match review.status.as_str() {
                    "open" => (
                        "Review cancelled",
                        "This review ended when its AI connection was switched off, moved or ended. Start a new review from the AI bot if the changes are still needed.",
                    ),
                    "saved" | "edited_and_saved" => (
                        "Review complete",
                        "The proposed changes were saved. There is nothing left to review.",
                    ),
                    "cancelled" => (
                        "Review cancelled",
                        if review.cancelled_by_tenant_switch {
                            crate::tenant_switch::TENANT_OFF_REVIEW_REASON
                        } else if review.cancelled_by_upgrade {
                            "This review ended when Bilibi was updated. Anything already saved stays saved. Ask your AI again for the rest."
                        } else {
                            "This review ended when its AI connection was switched off, moved or ended. Start a new review from the AI bot if the changes are still needed."
                        },
                    ),
                    "replaced" => (
                        "Review replaced",
                        "A newer review replaced this one, so nothing here can be approved. Open the newer review from the AI bot or the bell's To do list.",
                    ),
                    "uncertain" => (
                        "Review outcome needs checking",
                        "The result could not be confirmed. Check the affected records before starting another review.",
                    ),
                    _ => ("Review ended", "There is nothing left to review."),
                }
            };
            Html::render(&EmptyState::missing(title, reason).id("agent-review-ended"))
                .map_err(|_| Error::Internal)?
        };
        let mut body = if self.frame == "review-card" {
            Html::render(&bilibi_ui::BackLink {
                href: crate::reviews_ui::REVIEWS_PATH,
                id: "agent-review-back",
                title: "AI reviews",
                class: "",
            })
            .map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        let header = Html::render(&bilibi_ui::Header {
            title: Html::text(match review.status.as_str() {
                "saved" | "edited_and_saved" => "Review complete",
                "uncertain" => "Review receipt",
                _ => "Review entries",
            }),
            ..Default::default()
        })
        .map_err(|_| Error::Internal)?;
        body.push(&header);
        body.push(&content);
        Html::render(&bilibi_ui::Page {
            id: "agent-review-page",
            variant: bilibi_ui::PageVariant::Detail,
            body,
            ..Default::default()
        })
        .map(|html| html.to_string())
        .map_err(|_| Error::Internal)
    }

    async fn view(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        let review = self
            .pages
            .reviews
            .browser(db, scope, &self.review)
            .await
            .map_err(review_error)?;
        self.html(db, scope, &review).await
    }

    async fn event(
        &self,
        db: &mut Db,
        scope: &Scope,
        review: &BrowserReview,
        message: Value,
    ) -> Result<LiveBody> {
        Ok(LiveBody {
            html: if review.pending() {
                self.html(db, scope, review).await?
            } else {
                self.render(review, true, false, Html::EMPTY)?
            },
            events: vec![(
                "app-frame",
                json!({"frame": self.frame, "message": message}),
            )],
            ..LiveBody::default()
        })
    }

    fn tenant_off_event(&self, review: &BrowserReview, message: &Value) -> Result<LiveBody> {
        let mut events = Vec::new();
        if let Some(id) = message.get("id").cloned() {
            events.push((
                "app-frame",
                json!({
                    "frame": self.frame,
                    "message": {
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": mcp::tool_result(
                            json!({
                                "error": "ai_tenant_off",
                                "error_description": bilibi_agent_api::TENANT_OFF_MESSAGE,
                            }),
                            true,
                        ),
                    }
                }),
            ));
        }
        Ok(LiveBody {
            html: self.render(review, false, true, Html::EMPTY)?,
            events,
            ..LiveBody::default()
        })
    }
}

fn oauth_error(error: OAuthError) -> Error {
    match error {
        OAuthError::Other(error) => error,
        OAuthError::TenantOff => Error::Forbidden,
        _ => Error::Unauthorized,
    }
}

fn review_error(error: bilibi_agent_api::Error) -> Error {
    match error {
        bilibi_agent_api::Error::Backend(error) => error,
        bilibi_agent_api::Error::Forbidden => Error::Forbidden,
        bilibi_agent_api::Error::NotFound => Error::NotFound,
        bilibi_agent_api::Error::InvalidInput(_) => Error::Invalid,
        _ => Error::Internal,
    }
}

struct BrowserReviewAuthority {
    records: Arc<bilibi_records::Records>,
    access: Arc<AgentAccess>,
    claims: crate::AgentClaims,
    tenant: i64,
    user: i64,
    trace: String,
    report: Option<SelfReport>,
    client: Option<ClientIdentity>,
}
impl BrowserReviewAuthority {
    fn verify_with<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        lock: bool,
    ) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, lock, &self.trace, self.report.as_ref())
                .await
                .map_err(|error| match error {
                    OAuthError::TenantOff => Error::Refused("ai_tenant_off".into()),
                    other => oauth_error(other),
                })?
                .with_client_identity(self.client.clone());
            if (scope.tenant(), scope.user()) != (self.tenant, self.user) {
                return Err(Error::Forbidden);
            }
            Ok(PlanIdentity {
                credential_binding: format!("agent-connection:{}", self.claims.connection),
                scope,
            })
        })
    }
}
impl PlanAuthority for BrowserReviewAuthority {
    fn record_on_path(&self, path: &str) -> Option<(&'static str, String)> {
        self.records.record_on_path(path)
    }

    fn verify<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, true)
    }
    fn verify_unheld<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
    ) -> ProofFuture<'a, PlanIdentity> {
        self.verify_with(tx, false)
    }
    fn credential_hold(
        &self,
        _identity: &PlanIdentity,
    ) -> Option<bilibi_agent_api::plans::CredentialHold> {
        Some(bilibi_agent_api::plans::CredentialHold::Delegated {
            id: self.claims.connection,
            tenant: self.claims.tenant,
            user: self.claims.user,
        })
    }
}

impl LiveState<Scope, Error> for BrowserReviewPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let LiveInput::Event(event) = request.input else {
                let review = self
                    .pages
                    .reviews
                    .browser(request.db, request.scope, &self.review)
                    .await
                    .map_err(review_error)?;
                return Ok(LiveBody {
                    html: self.html(request.db, request.scope, &review).await?,
                    ..LiveBody::default()
                });
            };
            if event.get("type").and_then(Value::as_str) != Some("app-frame") {
                return Err(Error::Invalid);
            }
            return self.answer(request.db, request.scope, event).await;
        })
    }
}

impl BrowserReviewPage {
    /// The review card's bridge. The chat page calls this and keeps its own
    /// HTML; the events address `self.frame`.
    pub(crate) async fn answer(
        &self,
        db: &mut Db,
        scope: &Scope,
        event: &Value,
    ) -> Result<LiveBody> {
        let wire = event
            .get("bridge")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?;
        let message: Value = serde_json::from_str(wire).map_err(|_| Error::Invalid)?;
        let review = self
            .pages
            .reviews
            .browser(db, scope, &self.review)
            .await
            .map_err(review_error)?;
        let terminal_retry = message["method"] == "tools/call"
            && matches!(
                message.pointer("/params/name").and_then(Value::as_str),
                Some("review_status" | "review_outcome")
            )
            && message
                .pointer("/params/arguments/review_id")
                .and_then(Value::as_str)
                == Some(self.review.as_str());
        if !review.pending() && !terminal_retry {
            return Ok(LiveBody {
                html: self.html(db, scope, &review).await?,
                ..LiveBody::default()
            });
        }
        let claims = match self
            .pages
            .access
            .review_claims(db, scope, review.connection, review.tenant, review.user)
            .await
        {
            Ok(claims) => claims,
            Err(OAuthError::TenantOff) => return self.tenant_off_event(&review, &message),
            Err(error) => return Err(oauth_error(error)),
        };
        let report = review
            .agent_self_report
            .as_deref()
            .and_then(SelfReport::parse);
        let client = review
            .client_identity
            .as_deref()
            .and_then(ClientIdentity::parse);
        let trace = format!("review-{}", self.review);
        let authority = BrowserReviewAuthority {
            records: self.pages.records.clone(),
            access: self.pages.access.clone(),
            claims: claims.clone(),
            tenant: review.tenant,
            user: review.user,
            trace: trace.clone(),
            report: report.clone(),
            client: client.clone(),
        };
        let agent_scope = match self
            .pages
            .access
            .seal(db, &claims, &trace, report.as_ref())
            .await
        {
            Ok(scope) => scope.with_client_identity(client),
            Err(OAuthError::TenantOff) => return self.tenant_off_event(&review, &message),
            Err(error) => return Err(oauth_error(error)),
        };
        if (agent_scope.tenant(), agent_scope.user()) != (review.tenant, review.user) {
            return Err(Error::Forbidden);
        }
        if message.get("method").and_then(Value::as_str) == Some("open") {
            let mut card = review.card.clone();
            card["tenant_name"] = json!(agent_scope.tenant_name);
            if (scope.tenant(), scope.user()) != (review.tenant, review.user) {
                card["other_tenant"] = json!(true);
            }
            return self
                .event(
                    db,
                    scope,
                    &review,
                    json!({
                        "jsonrpc":"2.0",
                        "method":"ui/notifications/tool-result",
                        "params":mcp::tool_result(card, false)
                    }),
                )
                .await;
        }
        let id = message.get("id").cloned().ok_or(Error::Invalid)?;
        if message.get("method").and_then(Value::as_str) != Some("tools/call") {
            return self.event(db,
                    scope,
                    &review,
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}),
                )
                .await;
        }
        let name = message
            .pointer("/params/name")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?;
        let arguments = message
            .pointer("/params/arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let session = mcp::Session {
            scope: &agent_scope,
            authority: &authority,
            step_up: &self.pages.step_up,
            reviews: &self.pages.reviews,
            chat: None,
        };
        // The dispatcher includes every plan and commit path. Keep its
        // future out of the enclosing Chat and standalone live updates.
        let result = Box::pin(mcp::card_call(
            db,
            &self.pages.registry,
            &self.pages.plans,
            session,
            name,
            arguments,
        ))
        .await?;
        self.event(
            db,
            scope,
            &review,
            json!({"jsonrpc":"2.0","id":id,"result":result}),
        )
        .await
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
// ---- /oauth/authorize --------------------------------------------------------

struct AuthorizePage {
    pages: Pages,
    query: HashMap<String, String>,
    params: AuthorizeParams,
    request: Option<AuthorizationRequest>,
    duplicates: Vec<ConnectionSummary>,
    error: Option<Cow<'static, str>>,
    /// Why the request could not be offered for consent, for its record.
    refused: Option<OAuthError>,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AuthorizeEvent {
    Approve {
        #[serde(flatten)]
        fields: BTreeMap<String, Value>,
    },
    Deny,
    Dismiss,
}
#[derive(Template)]
#[template(path = "authorize.html")]
struct AuthorizeView<'a> {
    approver: String,
    tenant: &'a str,
    can_do: String,
    connections: Html,
    actions: Html,
    error: Option<&'a str>,
    tenant_ai_enabled: bool,
    request: Option<&'a AuthorizationRequest>,
    duplicates: Vec<DuplicateView>,
    replacement: RadioGroup,
}
fn authorize_message(error: &OAuthError) -> Cow<'static, str> {
    match error {
        OAuthError::ClientDocument(why) => {
            format!("Bilibi cannot connect this app. The app's client metadata document {why}.")
                .into()
        }
        OAuthError::PersonRequired => {
            "Connect from your own account. Agents and people viewing as someone else cannot approve connections.".into()
        }
        OAuthError::InvalidClient => {
            "This app has not registered a connection. Return to the app and start sign-in again.".into()
        }
        _ => {
            "This connection request is invalid. Return to your client and start a new connection.".into()
        }
    }
}
/// RFC 3986 unreserved characters pass; everything else is percent-encoded.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}
impl AuthorizePage {
    /// The request is validated against its client registration before
    /// consent renders; an invalid one shows an error and never redirects.
    async fn new(
        db: &mut Db,
        pages: Pages,
        query: &HashMap<String, String>,
        scope: &Scope,
    ) -> Result<Self> {
        if query.values().any(|value| value.len() > 2048) {
            return Err(Error::Invalid);
        }
        let params: AuthorizeParams =
            serde_json::from_value(serde_json::to_value(query).map_err(|_| Error::Invalid)?)
                .map_err(|_| Error::Invalid)?;
        let mut page = Self {
            query: query.clone(),
            params,
            request: None,
            duplicates: Vec::new(),
            error: None,
            refused: None,
            pages,
        };
        page.validate(db).await?;
        if let Some(request) = &page.request {
            page.duplicates = duplicates(db, &page.pages, scope, &request.client_name).await?;
        }
        Ok(page)
    }
    async fn validate(&mut self, db: &mut Db) -> Result<()> {
        match self
            .pages
            .access
            .authorization_request(db, &self.params, &self.pages.resource())
            .await
        {
            Ok(request) => {
                self.request = Some(request);
                self.error = None;
                self.refused = None;
            }
            Err(error) => {
                let error = refusal(error)?;
                self.request = None;
                self.error = Some(authorize_message(&error));
                self.refused = Some(error);
            }
        }
        Ok(())
    }
    /// What the person saw when the address opened: the app asking, or why not.
    async fn record_shown(&self, db: &Db, scope: &Scope) -> Result<()> {
        let (access, who) = (&self.pages.access, Who::Person(scope));
        if let Some(request) = &self.request {
            access
                .record_step(
                    db,
                    connect_log::CONSENT_SHOW,
                    who,
                    &request.client_id,
                    &request.client_name,
                )
                .await?;
        } else if let Some(error) = &self.refused {
            let (client_id, trail) = (&self.params.client_id, Trail::default());
            access
                .record_refused(db, connect_log::CONSENT_SHOW, who, client_id, trail, error)
                .await;
        }
        Ok(())
    }
    async fn view(&self, db: &Db, scope: &Scope) -> Result<String> {
        let client = db.get().await?;
        let display = self.pages.display(&**client, scope).await?;
        let tenant_ai_enabled =
            crate::tenant_switch::is_enabled(&**client, &self.pages.settings, scope.tenant())
                .await?;
        let duplicates =
            duplicate_views(db, &self.pages, scope, &self.duplicates, &display).await?;
        html(AuthorizeView {
            approver: approver(scope),
            tenant: &scope.tenant_name,
            can_do: can_do(&self.duplicates),
            connections: Html::render(&Button {
                id: "oauth-connections",
                href: "/settings/ai-connections",
                body: Html::text("AI Connect"),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?,
            actions: {
                let mut actions = Html::render(&Button {
                    variant: ButtonVariant::Primary,
                    id: "oauth-consent-approve",
                    button_type: "submit",
                    working: "Connecting…",
                    body: Html::text("Approve connection"),
                    ..Button::default()
                })
                .map_err(|_| Error::Internal)?;
                actions.push(
                    &Html::render(&Button {
                        id: "oauth-consent-deny",
                        button_type: "button",
                        event: "deny",
                        working: "Refusing…",
                        body: Html::text("Refuse"),
                        ..Button::default()
                    })
                    .map_err(|_| Error::Internal)?,
                );
                actions
            },
            error: self.error.as_deref(),
            tenant_ai_enabled,
            request: self.request.as_ref(),
            replacement: replacement_choice(&duplicates),
            duplicates,
        })
    }
    /// The registered callback with the result, the client's `state` and the
    /// issuer (RFC 9207); any earlier value of those keys is replaced.
    fn return_to_client(&self, request: &AuthorizationRequest, result: (&str, &str)) -> String {
        let (base, existing) = request
            .redirect_uri
            .split_once('?')
            .map_or((request.redirect_uri.as_str(), ""), |(base, query)| {
                (base, query)
            });
        let mut pairs: Vec<String> = existing
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter(|pair| {
                let key = pair.split('=').next().unwrap_or("");
                !["code", "error", "state", "iss"].contains(&key)
            })
            .map(str::to_owned)
            .collect();
        for (key, value) in [
            result,
            ("state", request.state.as_str()),
            ("iss", self.pages.origin.as_str()),
        ] {
            pairs.push(format!("{}={}", encode(key), encode(value)));
        }
        format!("{base}?{}", pairs.join("&"))
    }
    async fn approve(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        replace: bool,
    ) -> Result<Option<String>> {
        let Some(request) = self.request.clone() else {
            return Ok(None);
        };
        match self
            .pages
            .access
            .authorize_reviewed(
                db,
                scope,
                &self.params,
                &self.pages.resource(),
                Some(&request),
                &if replace {
                    self.duplicates.iter().map(|r| r.id).collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
            )
            .await
        {
            Ok(code) => Ok(Some(self.return_to_client(&request, ("code", &code)))),
            Err(error) => {
                self.error = Some(authorize_message(&refusal(error)?));
                Ok(None)
            }
        }
    }
    /// Refusal revalidates the registered callback too.
    async fn deny(&mut self, db: &mut Db, scope: &Scope) -> Result<Option<String>> {
        if self.request.is_none() {
            return Ok(None);
        }
        self.validate(db).await?;
        if let Some(request) = &self.request {
            let who = Who::Person(scope);
            self.pages
                .access
                .record_step(
                    db,
                    connect_log::CONSENT_DENY,
                    who,
                    &request.client_id,
                    &request.client_name,
                )
                .await?;
        } else if let Some(error) = &self.refused {
            let (who, trail) = (Who::Person(scope), Trail::default());
            let client_id = &self.params.client_id;
            self.pages
                .access
                .record_refused(db, connect_log::CONSENT_DENY, who, client_id, trail, error)
                .await;
        }
        Ok(self
            .request
            .as_ref()
            .map(|request| self.return_to_client(request, ("error", "access_denied"))))
    }
}
impl LiveState<Scope, Error> for AuthorizePage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    match serde_json::from_value::<AuthorizeEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        AuthorizeEvent::Approve { fields } => {
                            if let Some(replace) = replacement(&fields, !self.duplicates.is_empty())
                            {
                                redirect = self.approve(request.db, request.scope, replace).await?
                            } else {
                                self.error = Some(authorize_message(&OAuthError::InvalidRequest));
                            }
                        }
                        AuthorizeEvent::Deny => {
                            redirect = self.deny(request.db, request.scope).await?
                        }
                        AuthorizeEvent::Dismiss => self.error = None,
                    }
                }
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?,
                query: self.query.clone(),
                redirect,
                ..LiveBody::default()
            })
        })
    }
}

// ---- /settings/ai-connections -------------------------------------------------

struct ConnectionsPage {
    pages: Pages,
    viewer: Option<Scope>,
    columns: KeptColumns,
    role_cap_columns: KeptColumns,
    pending: Option<i64>,
    pending_permission: Option<crate::save_without_asking_ui::PendingPermission>,
    pending_chat_push: Option<crate::chat_push_ui::PendingChatPush>,
    rename_statuses: CommitStates,
    pending_role_cap: Option<crate::role_caps_ui::PendingRoleCap>,
    pending_tenant_ai_off: bool,
    flash: Option<Flash>,
    show_earlier: bool,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ConnectionsEvent {
    SaveRequest {
        job: String,
        connection: String,
    },
    Grid {
        #[serde(flatten)]
        fields: BTreeMap<String, Value>,
    },
    RoleCapsGrid {
        #[serde(flatten)]
        fields: BTreeMap<String, Value>,
    },
    Revoke {
        id: String,
    },
    CancelRevoke,
    ConfirmRevoke,
    SwitchOn {
        id: String,
    },
    SwitchOff {
        id: String,
    },
    Permission {
        id: String,
    },
    CancelPermission,
    ConfirmPermission {
        level: String,
    },
    ChatPush {
        id: String,
    },
    CancelChatPush,
    SaveChatPush {
        #[serde(default)]
        push_url: String,
        #[serde(default)]
        app_url: String,
        #[serde(default)]
        rotate_secret: Option<Value>,
    },
    RenameConnectionLabel {
        id: String,
        field: String,
        original: String,
        value: String,
    },
    RenameConnectionHandle {
        id: String,
        field: String,
        original: String,
        value: String,
    },
    RoleCap {
        role_code: String,
    },
    CancelRoleCap,
    ConfirmRoleCap {
        level: String,
    },
    TenantAiOff,
    CancelTenantAiOff,
    ConfirmTenantAiOff,
    TenantAiOn,
    ShowEarlier,
    HideEarlier,
    #[serde(rename = "clear-flash")]
    ClearFlash {
        key: String,
    },
}
pub struct ConnectionRow {
    pub id: String,
    pub dom_id: String,
    pub toggle_id: String,
    pub revoke_id: String,
    pub agent_id: String,
    pub handle: String,
    pub approved_client: String,
    pub enabled: bool,
    pub permission: Html,
    pub chat_delivery: Html,
    pub status: String,
    /// Other stated IDs, sorted, comma-separated; empty when none.
    pub seen: String,
    /// Self-reported `harness/model-version-effort` values, newest first,
    /// comma-separated; empty when none.
    pub self_report: String,
    pub client_identity: String,
    pub last_used: Html,
    pub latest_refusal: Html,
    pub revoked: bool,
}
#[derive(Template)]
#[template(path = "auto_save_cell.html")]
struct AutoSaveCell<'a> {
    label: &'a str,
    control: Html,
}
#[derive(Template)]
#[template(
    source = r#"{% import "datetime.html" as time %}{% call time::datetime(instant=instant) %}{% endcall %}"#,
    ext = "html"
)]
struct ConnectionInstant {
    instant: Instant,
}
#[derive(Template)]
#[template(
    source = r#"{% import "datetime.html" as time %}<span class="inline-block min-w-0 first-letter:uppercase"><span class="text-danger">{{ reason }}</span> <span class="text-ink-subtle">· {% call time::datetime(instant=instant) %}{% endcall %}</span></span>"#,
    ext = "html"
)]
struct ConnectionRefusalCell {
    reason: &'static str,
    instant: Instant,
}

#[derive(Template)]
#[template(path = "connection_status.html")]
struct ConnectionStatus<'a> {
    toggle: Html,
    detail: &'a str,
}

#[derive(Template)]
#[template(path = "connections.html")]
struct ConnectionsView<'a> {
    connected: bool,
    needs_timer: bool,
    needs_sign_in: bool,
    jobs: Vec<(&'static str, String, Html)>,
    flash: FlashMap<'a>,
    header: Html,
    show_ownership: bool,
    table: Html,
    history: Html,
    pending: Option<i64>,
    pending_tenant_ai_off: bool,
    tenant_ai_enabled: bool,
    auto_save_modal: Html,
    chat_push_modal: Html,
    role_cap_modal: Html,
    tenant_admin: Html,
    /// Impersonation and an agent facet see the table's refusal, not the prompt.
    can_manage_tenant_switch: bool,
    show_setup: bool,
    /// The paste-ready text, shown whole so the person sees what the agent is told.
    prompt_text: String,
    /// A copy reachable only from this computer or network gets the extra
    /// help; the same test as the AI status panel's `local_only`.
    local_help: bool,
    /// Offer the ChatGPT plugin ZIP; see `offers_plugin`.
    plugin: bool,
    plugin_href: &'static str,
    /// Where a person types the code a device-flow app shows.
    device_href: &'static str,
    /// The MCP address and the name a tool saves it under, for the manual steps.
    address: String,
    server_name: String,
}
/// What a person on their own account sees below the table.
struct Setup {
    prompt: String,
    address: String,
    server_name: String,
    local_only: bool,
    plugin: bool,
}
impl ConnectionsPage {
    /// The address takes no query. Older links carried `?client_id=` and still open the tab.
    fn new(pages: Pages, viewer: Option<Scope>) -> Result<Self> {
        // columns: CONNECTIONS
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-agent-connections",
            ListColumns::mount(
                "agent-connections",
                vec![
                    BuiltinColumn::new("agent", "App"),
                    BuiltinColumn::new("handle", "Handle"),
                    BuiltinColumn::new("approved_client", "Approved from"),
                    BuiltinColumn::new("last_used", "Last used"),
                    BuiltinColumn::new("status", "Status"),
                    BuiltinColumn::new("latest_refusal", "Latest refusal"),
                    BuiltinColumn::new("permission", "Permissions"),
                    BuiltinColumn::new("chat_delivery", "Chat delivery"),
                ],
            )
            .map_err(|_| Error::Internal)?
            .with_record_fields([
                bilibi_ui::RecordField::new(
                    "seen",
                    "Also known as",
                    bilibi_ui::RecordFieldType::String,
                ),
                bilibi_ui::RecordField::new(
                    "self_report",
                    SelfReport::LABEL,
                    bilibi_ui::RecordFieldType::String,
                ),
                bilibi_ui::RecordField::new(
                    "client_identity",
                    ClientIdentity::LABEL,
                    bilibi_ui::RecordFieldType::String,
                ),
            ]),
            &Default::default(),
        );
        let role_cap_columns = KeptColumns::later(
            pages.views.clone(),
            "core-agent-role-caps",
            crate::role_caps_ui::columns()?,
            &Default::default(),
        );
        Ok(Self {
            pages,
            viewer,
            columns,
            pending: None,
            pending_permission: None,
            pending_chat_push: None,
            rename_statuses: CommitStates::default(),
            pending_role_cap: None,
            pending_tenant_ai_off: false,
            role_cap_columns,
            flash: None,
            show_earlier: false,
        })
    }
    /// Only the person may set up their own connection.
    async fn setup(&self, db: &Db, scope: &Scope) -> Result<Option<Setup>> {
        if super::self_service(scope).is_err() {
            return Ok(None);
        }
        let client = db.get().await?;
        let instance = Instance::resolve(&self.pages.settings, &**client).await?;
        Ok(Some(Setup {
            prompt: setup_prompt::prompt(&instance),
            address: setup_prompt::address(&instance),
            server_name: setup_prompt::server_name(&instance),
            local_only: !instance.public_address(),
            plugin: super::offers_plugin(scope, &instance.origin),
        }))
    }
    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        self.role_cap_columns.ready(db, scope).await?;
        let (rows, error) = match self.pages.access.list_connections(db, scope).await {
            Ok(rows) => (rows, None),
            Err(error) => {
                refusal(error)?;
                (
                    Vec::new(),
                    Some("Use your own account to manage connections."),
                )
            }
        };
        let (display, last_use, tenant_ai_enabled, can_manage_tenant_switch, role_caps_entries) = {
            let client = db.get().await?;
            let display = self.pages.display(&**client, scope).await?;
            let tenant_ai_enabled =
                crate::tenant_switch::is_enabled(&**client, &self.pages.settings, scope.tenant())
                    .await?;
            let last_use = if error.is_none() {
                self.pages
                    .integration
                    .own_agent_last_use(&**client, scope)
                    .await?
            } else {
                Default::default()
            };
            let can_manage_tenant_switch = error.is_none()
                && bilibi_authz::holds_proof(&**client, scope, crate::MANAGE_TENANT_SWITCH)
                    .await
                    .unwrap_or(false);
            let role_caps_entries = if error.is_none()
                && bilibi_authz::holds_proof(&**client, scope, crate::MANAGE_PERMISSION_CAPS)
                    .await
                    .unwrap_or(false)
            {
                Some(
                    crate::role_caps::list_role_caps(&**client, &self.pages.settings, scope)
                        .await?,
                )
            } else {
                None
            };
            (
                display,
                last_use,
                tenant_ai_enabled,
                can_manage_tenant_switch,
                role_caps_entries,
            )
        };
        // Ended connections stay under **Show earlier connections**, so the
        // table lists only the connections that can still act.
        let can_save = error.is_none()
            && tenant_ai_enabled
            && bilibi_authz::holds_proof(
                &**db.get().await?,
                scope,
                crate::contributions::CHAT_VIEW,
            )
            .await?;
        let company = scope.current_company().map(|id| id.get());
        let mut apps = Vec::new();
        let mut needs_sign_in = false;
        if can_save {
            let client = db.get().await?;
            for app in &rows {
                if crate::standing::can_run(&self.pages.access, &**client, app, company).await? {
                    apps.push(app);
                }
            }
            if apps.is_empty() {
                for app in &rows {
                    needs_sign_in |= crate::standing::needs_company_sign_in(
                        &self.pages.access,
                        &**client,
                        app,
                        company,
                    )
                    .await?;
                }
            }
        }
        let connected = !apps.is_empty();
        let needs_timer = apps.iter().any(|app| !app.chat_push_configured);
        let context = crate::standing::ui::job_context(db, scope).await?;
        let jobs = self
            .pages
            .registry
            .ready_jobs
            .iter()
            .enumerate()
            .map(|(index, (key, job))| {
                Ok((
                    job.title,
                    format!("{}\n{context}", job.prompt()),
                    crate::standing::ui::save_control(key, index, &apps)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let has_earlier = rows.iter().any(|row| row.revoked_at.is_some());
        let rows = rows
            .into_iter()
            .filter(|row| row.revoked_at.is_none() || self.show_earlier)
            .map(|row| {
                Ok(ConnectionRow {
                    last_used: last_use
                        .get(&row.id.to_string())
                        .map(|at| {
                            let instant =
                                instant(&display, format!("connection-{}-used", row.id), *at)?;
                            Html::render(&ConnectionInstant { instant })
                                .map_err(|_| Error::Internal)
                        })
                        .transpose()?
                        .unwrap_or_else(|| Html::text("Not used yet")),
                    latest_refusal: row
                        .last_refusal
                        .as_ref()
                        .filter(|refusal| {
                            refusal.tenant == Some(scope.tenant())
                                && last_use
                                    .get(&row.id.to_string())
                                    .is_none_or(|at| *at <= refusal.occurred_at)
                        })
                        .map(|refusal| {
                            let instant = instant(
                                &display,
                                format!("connection-{}-refusal", row.id),
                                refusal.occurred_at,
                            )?;
                            let reason = crate::refusal_reason(&refusal.code);
                            Html::render(&ConnectionRefusalCell { reason, instant })
                                .map_err(|_| Error::Internal)
                        })
                        .transpose()?
                        .unwrap_or(Html::EMPTY),
                    id: row.id.to_string(),
                    dom_id: format!("connections-{}", row.id),
                    toggle_id: format!("connection-toggle-{}", row.id),
                    revoke_id: format!("revoke-{}", row.id),
                    approved_client: row.approved_client,
                    enabled: row.enabled,
                    permission: if row.revoked_at.is_some() {
                        Html::EMPTY
                    } else {
                        let id_text = row.id.to_string();
                        let control = Html::render(&IconButton {
                            id: &format!("connection-permission-{}", row.id),
                            title: "Change permissions",
                            event: "permission",
                            name: "id",
                            value: &id_text,
                            ..IconButton::edit("Change permissions")
                        })
                        .map_err(|_| Error::Internal)?;
                        Html::render(&AutoSaveCell {
                            label: row.permission.label(),
                            control,
                        })
                        .map_err(|_| Error::Internal)?
                    },
                    chat_delivery: if row.revoked_at.is_some() {
                        Html::EMPTY
                    } else {
                        let id_text = row.id.to_string();
                        let control = Html::render(&IconButton {
                            id: &format!("connection-chat-push-{}", row.id),
                            title: "Configure chat delivery",
                            event: "chat_push",
                            name: "id",
                            value: &id_text,
                            ..IconButton::edit("Configure chat delivery")
                        })
                        .map_err(|_| Error::Internal)?;
                        Html::render(&AutoSaveCell {
                            label: if let Some(error) = row.chat_push_last_error.as_deref() {
                                error
                            } else if row.chat_push_configured {
                                "Push ready"
                            } else {
                                "Checks in"
                            },
                            control,
                        })
                        .map_err(|_| Error::Internal)?
                    },
                    status: if row.revoked_at.is_some() {
                        crate::end_reason_status(row.end_reason.as_deref())
                    } else {
                        // A connection moved by `core.agent.tenant.switch`
                        // still answers to this page's switch and Revoke.
                        if !row.working_available && row.enabled {
                            format!(
                                "Unavailable · {}",
                                crate::save_without_asking_ui::UNAVAILABLE
                            )
                        } else if let Some(tenant) = row.working_in.as_ref() {
                            if !row.working_tenant_ai_enabled {
                                format!("Working in {tenant} · AI Connect is off")
                            } else {
                                format!("Working in {tenant}")
                            }
                        } else {
                            // Whether the app has ever called is the Last used
                            // column's job; this page cannot know it is live now.
                            String::new()
                        }
                    },
                    seen: row
                        .seen_agent_ids
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    client_identity: row
                        .observed_clients
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                    self_report: {
                        let mut reports: Vec<_> = row.self_reported_agents.into_iter().collect();
                        reports.sort_by(|a, b| (&b.1, &b.0).cmp(&(&a.1, &a.0)));
                        reports
                            .into_iter()
                            .map(|(report, _)| report)
                            .collect::<Vec<_>>()
                            .join(", ")
                    },
                    revoked: row.revoked_at.is_some(),
                    agent_id: row.label,
                    handle: row.handle,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rows = rows
            .into_iter()
            .map(|row| {
                let name = if row.revoked {
                    Html::text(&row.agent_id)
                } else {
                    let field_id = format!("connection-label-{}", row.id);
                    let mut field = InlineField::new(&field_id, "label", "App name", &row.agent_id)
                        .status(self.rename_statuses.get(&field_id))
                        .allow_empty();
                    field.id_value = row.id.clone();
                    field.save_event = "rename_connection_label".into();
                    Html::render(&InlineEdit { field }).map_err(|_| Error::Internal)?
                };
                let handle = if row.revoked {
                    let trimmed = row.handle.trim();
                    if trimmed.is_empty() {
                        Html::EMPTY
                    } else {
                        Html::text(&format!("@{trimmed}"))
                    }
                } else {
                    let field_id = format!("connection-handle-{}", row.id);
                    let mut field = InlineField::new(&field_id, "handle", "Handle", &row.handle)
                        .status(self.rename_statuses.get(&field_id));
                    field.id_value = row.id.clone();
                    field.save_event = "rename_connection_handle".into();
                    Html::render(&InlineEdit { field }).map_err(|_| Error::Internal)?
                };
                let status = if row.revoked {
                    Html::text(&row.status)
                } else {
                    Html::render(&ConnectionStatus {
                        toggle: Html::render(&Toggle {
                            on: row.enabled,
                            label: &format!("{} connection", row.agent_id),
                            id: &row.toggle_id,
                            event: if row.enabled {
                                "switch_off"
                            } else {
                                "switch_on"
                            },
                            name: "id",
                            value: &row.id,
                            ..Toggle::default()
                        })
                        .map_err(|_| Error::Internal)?,
                        detail: &row.status,
                    })
                    .map_err(|_| Error::Internal)?
                };
                let mut rendered = FlexRow::new(&row.id)
                    .slot("agent", name)
                    .slot("handle", handle)
                    .slot("approved_client", Html::text(&row.approved_client))
                    .slot("last_used", row.last_used)
                    .slot("status", status)
                    .slot("latest_refusal", row.latest_refusal)
                    .slot("permission", row.permission)
                    .slot("chat_delivery", row.chat_delivery)
                    .slot(
                        "seen",
                        if row.seen.is_empty() {
                            Html::EMPTY
                        } else {
                            Html::render(&Badge::status(BadgeKind::Warning, &row.seen))
                                .map_err(|_| Error::Internal)?
                        },
                    )
                    .slot("self_report", Html::text(&row.self_report))
                    .slot("client_identity", Html::text(&row.client_identity));
                rendered.dom_id = Some(row.dom_id);
                if !row.revoked {
                    rendered.actions = Html::render(&IconButton {
                        id: &row.revoke_id,
                        event: "revoke",
                        name: "id",
                        value: &row.id,
                        ..IconButton::new("unlink", "Revoke connection")
                    })
                    .map_err(|_| Error::Internal)?;
                }
                Ok(rendered)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut rows = rows;
        if error.is_none() {
            let other = self
                .pages
                .access
                .connections_in_other_memberships(db, scope)
                .await
                .map_err(|error| match refusal(error) {
                    Err(error) => error,
                    Ok(_) => Error::Forbidden,
                })?;
            rows.extend(other.into_iter().map(|row| {
                let mut preview = FlexRow::new(format!("membership-{}", row.id))
                    .slot("agent", Html::text(&row.label))
                    .slot("handle", Html::EMPTY)
                    .slot("latest_refusal", Html::EMPTY)
                    .slot(
                        "status",
                        Html::text(&format!(
                            "Connected in {} only. Approve again to use here.",
                            row.tenant
                        )),
                    );
                preview.dom_id = Some(format!("membership-connection-{}", row.id));
                preview
            }));
        }
        // A connection held in another tenant has a key of its own and loads nothing.
        let ids: Vec<String> = rows
            .iter()
            .map(|row| row.key.clone())
            .filter(|key| key.parse::<i64>().is_ok())
            .collect();
        CONNECTIONS.load(db, scope, &mut self.columns, ids).await?;
        let mut table = FlexTable::new("agent-connections", self.columns.flex_columns(), rows)
            .phone_columns(&["agent", "status", "permission", "handle", "chat_delivery"]);
        self.columns.apply_to(&mut table);
        table.actions = true;
        table.empty = Some(TableEmpty::State(if let Some(error) = error {
            EmptyState::missing("Connections unavailable", error).id("connections-error")
        } else {
            EmptyState::missing("No AI bots connected", "").id("connections-empty")
        }));
        let render = |rendered: askama::Result<Html>| rendered.map_err(|_| Error::Internal);
        let auto_save_modal = match &self.pending_permission {
            Some(pending) => {
                crate::save_without_asking_ui::render_modal("connections-permission", pending)?
            }
            None => Html::EMPTY,
        };
        let chat_push_modal = match &self.pending_chat_push {
            Some(pending) => crate::chat_push_ui::render_modal(pending)?,
            None => Html::EMPTY,
        };
        let role_cap_modal = match &self.pending_role_cap {
            Some(pending) if role_caps_entries.is_some() => {
                crate::role_caps_ui::render_modal(pending)?
            }
            _ => Html::EMPTY,
        };
        let mut tenant_admin = Html::EMPTY;
        if can_manage_tenant_switch || role_caps_entries.is_some() {
            tenant_admin.push(&crate::tenant_switch_ui::render_heading(
                &scope.tenant_name,
            )?);
            if can_manage_tenant_switch {
                tenant_admin.push(&crate::tenant_switch_ui::render_control(tenant_ai_enabled)?);
            }
            if let Some(entries) = role_caps_entries.as_deref() {
                let codes = entries.iter().map(|entry| entry.code.clone());
                crate::role_caps_ui::ROLES
                    .load(db, scope, &mut self.role_cap_columns, codes)
                    .await?;
                tenant_admin.push(&crate::role_caps_ui::render_section(
                    &self.role_cap_columns,
                    entries,
                )?);
            }
        }
        let setup = self.setup(db, scope).await?;
        let show_ownership = {
            let client = db.get().await?;
            bilibi_tenancy::ownership_visible(&**client, scope).await?
        };
        let prompt = setup.as_ref().map(|setup| setup.prompt.clone());
        let show_setup = prompt.is_some();
        html(ConnectionsView {
            connected,
            needs_timer,
            needs_sign_in,
            jobs,
            flash: flash_map(self.flash.as_ref()),
            header: render(Html::render(&bilibi_ui::Header {
                title: Html::text("My settings"),
                ..bilibi_ui::Header::default()
            }))?,
            show_ownership,
            table: render(Html::render(&table))?,
            history: if has_earlier {
                render(Html::render(&Button {
                    class: "mt-2",
                    event: if self.show_earlier {
                        "hide_earlier"
                    } else {
                        "show_earlier"
                    },
                    body: Html::text(if self.show_earlier {
                        "Hide earlier connections"
                    } else {
                        "Show earlier connections"
                    }),
                    ..Button::default()
                }))?
            } else {
                Html::EMPTY
            },
            pending: self.pending,
            pending_tenant_ai_off: self.pending_tenant_ai_off && can_manage_tenant_switch,
            tenant_ai_enabled,
            auto_save_modal,
            chat_push_modal,
            role_cap_modal,
            tenant_admin,
            can_manage_tenant_switch,
            show_setup,
            prompt_text: prompt.unwrap_or_default(),
            local_help: setup.as_ref().is_some_and(|setup| setup.local_only),
            plugin: setup.as_ref().is_some_and(|setup| setup.plugin),
            plugin_href: super::PLUGIN_DOWNLOAD,
            device_href: super::DEVICE_PAGE,
            address: setup
                .as_ref()
                .map(|setup| setup.address.clone())
                .unwrap_or_default(),
            server_name: setup.map(|setup| setup.server_name).unwrap_or_default(),
        })
    }
    async fn confirm(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<()> {
        let Some(id) = self.pending.take() else {
            return Ok(());
        };
        self.flash = Some(
            match crate::connections_ops::revoke_from_page(db, scope, credential, id).await {
                Ok(()) => Flash::new(StatusKind::Success, "Connection revoked."),
                Err(Error::NotFound) => Flash::new(
                    StatusKind::Error,
                    "Could not revoke the connection, which may already be revoked.",
                ),
                Err(error) => return Err(error),
            },
        );
        Ok(())
    }
}
fn parse_connection_id(id: &str) -> Result<i64> {
    id.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid)
}
impl ConnectionsPage {
    async fn switch_on(&self, db: &mut Db, scope: &Scope, id: &str) -> Result<()> {
        self.pages
            .access
            .set_enabled(db, scope, parse_connection_id(id)?, true)
            .await
            .map_err(|e| match e {
                OAuthError::Other(e) => e,
                _ => Error::Forbidden,
            })
    }
}
impl LiveState<Scope, Error> for ConnectionsPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    match serde_json::from_value::<ConnectionsEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        ConnectionsEvent::SaveRequest { job, connection } => {
                            self.flash = Some(
                                match crate::standing::ui::save(
                                    &self.pages,
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    &job,
                                    &connection,
                                )
                                .await
                                {
                                    Ok(()) => {
                                        redirect = Some("/ai/chat#saved-requests".to_owned());
                                        Flash::new(StatusKind::Success, "Request saved.")
                                    }
                                    Err(Error::Invalid | Error::Forbidden | Error::NotFound) => {
                                        Flash::new(
                                            StatusKind::Error,
                                            "Choose an AI app working in this tenant. A company sign-in app needs its own company.",
                                        )
                                    }
                                    Err(error) => return Err(error),
                                },
                            );
                        }
                        ConnectionsEvent::Grid { fields } => {
                            let value = serde_json::to_value(fields).map_err(|_| Error::Invalid)?;
                            let values = params::string_values_checked(&value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?;
                            self.columns
                                .handle(request.db, request.scope, &values)
                                .await;
                        }
                        ConnectionsEvent::RoleCapsGrid { fields } => {
                            let value = serde_json::to_value(fields).map_err(|_| Error::Invalid)?;
                            let values = params::string_values_checked(&value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?;
                            self.role_cap_columns
                                .handle(request.db, request.scope, &values)
                                .await;
                        }
                        ConnectionsEvent::Revoke { id } => {
                            self.pending = Some(parse_connection_id(&id)?);
                        }
                        ConnectionsEvent::CancelRevoke => self.pending = None,
                        ConnectionsEvent::ConfirmRevoke => {
                            self.confirm(request.db, request.scope, request.credential)
                                .await?
                        }
                        ConnectionsEvent::SwitchOn { id } => {
                            self.switch_on(request.db, request.scope, &id).await?;
                        }
                        ConnectionsEvent::SwitchOff { id } => {
                            let id = parse_connection_id(&id)?;
                            crate::connections_ops::switch_off_from_page(
                                request.db,
                                request.scope,
                                request.credential,
                                id,
                            )
                            .await?;
                        }
                        ConnectionsEvent::Permission { id } => {
                            let id = parse_connection_id(&id)?;
                            let app = self
                                .pages
                                .access
                                .list_connections(request.db, request.scope)
                                .await
                                .map_err(oauth_error)?
                                .into_iter()
                                .find(|row| row.id == id && row.revoked_at.is_none())
                                .ok_or(Error::NotFound)?;
                            self.pending_permission =
                                Some(crate::save_without_asking_ui::PendingPermission::open(app));
                        }
                        ConnectionsEvent::CancelPermission => self.pending_permission = None,
                        ConnectionsEvent::ChatPush { id } => {
                            let id = parse_connection_id(&id)?;
                            let app = self
                                .pages
                                .access
                                .list_connections(request.db, request.scope)
                                .await
                                .map_err(oauth_error)?
                                .into_iter()
                                .find(|row| row.id == id && row.revoked_at.is_none())
                                .ok_or(Error::NotFound)?;
                            self.pending_chat_push =
                                Some(crate::chat_push_ui::PendingChatPush::open(app));
                        }
                        ConnectionsEvent::CancelChatPush => self.pending_chat_push = None,
                        ConnectionsEvent::SaveChatPush {
                            push_url,
                            app_url,
                            rotate_secret,
                        } => {
                            if let Some(mut pending) = self.pending_chat_push.take() {
                                let rotate = match rotate_secret.as_ref() {
                                    Some(Value::Bool(b)) => *b,
                                    Some(Value::String(s)) => {
                                        matches!(s.as_str(), "1" | "true" | "on" | "yes")
                                    }
                                    _ => false,
                                };
                                match crate::chat_push_ui::save(
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    &mut pending,
                                    &push_url,
                                    &app_url,
                                    rotate,
                                )
                                .await?
                                {
                                    crate::chat_push_ui::SavePushOutcome::Saved => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Success,
                                            "AI Chat delivery saved.",
                                        ));
                                    }
                                    crate::chat_push_ui::SavePushOutcome::ShowSecret
                                    | crate::chat_push_ui::SavePushOutcome::Retry => {
                                        self.pending_chat_push = Some(pending);
                                    }
                                    crate::chat_push_ui::SavePushOutcome::Gone => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            "That connection is no longer active.",
                                        ));
                                    }
                                }
                            }
                        }
                        ConnectionsEvent::ConfirmPermission { level } => {
                            if let Some(mut pending) = self.pending_permission.take() {
                                match crate::save_without_asking_ui::confirm(
                                    &self.pages,
                                    request.db,
                                    request.scope,
                                    &mut pending,
                                    &level,
                                )
                                .await?
                                {
                                    crate::save_without_asking_ui::ConfirmOutcome::Applied => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Success,
                                            "Permission changed.",
                                        ));
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Confirm(url) => {
                                        redirect = Some(url)
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Retry => {
                                        self.pending_permission = Some(pending);
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Gone => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            "That connection is no longer active.",
                                        ));
                                    }
                                }
                            }
                        }
                        ConnectionsEvent::RenameConnectionLabel {
                            id,
                            field,
                            original,
                            value,
                        } => {
                            if field != "label" {
                                return Err(Error::Invalid);
                            }
                            let id = parse_connection_id(&id)?;
                            let label = value.trim();
                            let status = if !crate::valid_label(label) {
                                CommitStatus::refusal(
                                    "app name",
                                    label,
                                    &["must use 1 to 64 printable characters"],
                                )
                            } else {
                                match self
                                    .pages
                                    .access
                                    .rename_connection(
                                        request.db,
                                        request.scope,
                                        id,
                                        &original,
                                        label,
                                    )
                                    .await
                                {
                                    Ok(None) => CommitStatus::Saved,
                                    Ok(Some(current)) => CommitStatus::Conflict {
                                        label: "App name".into(),
                                        value: Html::text(&current),
                                    },
                                    Err(OAuthError::NotFound | OAuthError::InvalidGrant) => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            "This connection is no longer available to rename.",
                                        ));
                                        CommitStatus::failure()
                                    }
                                    Err(_) => CommitStatus::failure(),
                                }
                            };
                            self.rename_statuses
                                .put(format!("connection-label-{id}"), status);
                        }
                        ConnectionsEvent::RenameConnectionHandle {
                            id,
                            field,
                            original,
                            value,
                        } => {
                            if field != "handle" {
                                return Err(Error::Invalid);
                            }
                            let id = parse_connection_id(&id)?;
                            let normalized = crate::chat::normalize_handle(&value);
                            let status = match self
                                .pages
                                .access
                                .rename_handle(
                                    request.db,
                                    request.scope,
                                    id,
                                    Some(&original),
                                    &normalized,
                                )
                                .await
                            {
                                Ok(None) => CommitStatus::Saved,
                                Ok(Some(current)) => CommitStatus::Conflict {
                                    label: "Handle".into(),
                                    value: Html::text(&current),
                                },
                                Err(OAuthError::InvalidRequest) => CommitStatus::refusal(
                                    "handle",
                                    &normalized,
                                    &["use 1 to 63 lowercase letters, digits, hyphens or underscores, starting with a letter or digit"],
                                ),
                                Err(OAuthError::HandleTaken) => CommitStatus::refusal(
                                    "handle",
                                    &normalized,
                                    &["is already used by another live connection"],
                                ),
                                Err(OAuthError::NotFound | OAuthError::InvalidGrant) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        "This connection is no longer available to rename.",
                                    ));
                                    CommitStatus::failure()
                                }
                                Err(_) => CommitStatus::failure(),
                            };
                            self.rename_statuses
                                .put(format!("connection-handle-{id}"), status);
                        }
                        ConnectionsEvent::RoleCap { role_code } => {
                            let client = request.db.get().await?;
                            if super::self_service(request.scope).is_ok()
                                && bilibi_authz::holds_proof(
                                    &**client,
                                    request.scope,
                                    crate::MANAGE_PERMISSION_CAPS,
                                )
                                .await
                                .unwrap_or(false)
                            {
                                let entry = crate::role_caps::list_role_caps(
                                    &**client,
                                    &self.pages.settings,
                                    request.scope,
                                )
                                .await?
                                .into_iter()
                                .find(|role| role.code == role_code);
                                match entry {
                                    Some(role) => {
                                        self.pending_role_cap =
                                            Some(crate::role_caps_ui::PendingRoleCap::open(&role));
                                    }
                                    None => {
                                        self.flash =
                                            Some(Flash::new(StatusKind::Error, "Role not found."));
                                    }
                                }
                            } else {
                                self.flash = Some(Flash::new(
                                    StatusKind::Error,
                                    bilibi_ui::forbidden("change AI Connect role caps"),
                                ));
                            }
                        }
                        ConnectionsEvent::CancelRoleCap => self.pending_role_cap = None,
                        ConnectionsEvent::ConfirmRoleCap { level } => {
                            if let Some(mut pending) = self.pending_role_cap.take() {
                                match crate::role_caps_ui::confirm(
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    &mut pending,
                                    &level,
                                )
                                .await?
                                {
                                    crate::role_caps_ui::SaveRoleCapOutcome::Saved => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Success,
                                            "Role cap saved.",
                                        ));
                                    }
                                    crate::role_caps_ui::SaveRoleCapOutcome::Retry => {
                                        self.pending_role_cap = Some(pending);
                                    }
                                    crate::role_caps_ui::SaveRoleCapOutcome::Forbidden => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            bilibi_ui::forbidden("change AI Connect role caps"),
                                        ));
                                    }
                                }
                            }
                        }
                        ConnectionsEvent::TenantAiOff => {
                            let client = request.db.get().await?;
                            if super::self_service(request.scope).is_ok()
                                && bilibi_authz::holds_proof(
                                    &**client,
                                    request.scope,
                                    crate::MANAGE_TENANT_SWITCH,
                                )
                                .await
                                .unwrap_or(false)
                            {
                                self.pending_tenant_ai_off = true;
                            } else {
                                self.flash = Some(Flash::new(
                                    StatusKind::Error,
                                    bilibi_ui::forbidden("change AI Connect for this tenant"),
                                ));
                            }
                        }
                        ConnectionsEvent::CancelTenantAiOff => {
                            self.pending_tenant_ai_off = false;
                        }
                        ConnectionsEvent::ConfirmTenantAiOff => {
                            self.pending_tenant_ai_off = false;
                            match crate::tenant_switch::switch_off_from_page(
                                request.db,
                                request.scope,
                                request.credential,
                            )
                            .await
                            {
                                Ok(()) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Success,
                                        "AI Connect turned off in this tenant.",
                                    ));
                                }
                                Err(
                                    bilibi_agent_api::Error::Forbidden
                                    | bilibi_agent_api::Error::ChannelNotAllowed,
                                ) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        bilibi_ui::forbidden("change AI Connect for this tenant"),
                                    ));
                                }
                                Err(bilibi_agent_api::Error::Backend(error)) => return Err(error),
                                Err(_) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        "AI Connect could not be turned off.",
                                    ));
                                }
                            }
                        }
                        ConnectionsEvent::TenantAiOn => {
                            self.pending_tenant_ai_off = false;
                            match self
                                .pages
                                .access
                                .enable_tenant_ai(request.db, request.scope)
                                .await
                            {
                                Ok(_) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Success,
                                        "AI Connect turned on in this tenant.",
                                    ));
                                }
                                Err(OAuthError::AccessDenied) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        bilibi_ui::forbidden("change AI Connect for this tenant"),
                                    ));
                                }
                                Err(OAuthError::Other(error)) => return Err(error),
                                Err(_) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        "AI Connect could not be turned on.",
                                    ));
                                }
                            }
                        }
                        ConnectionsEvent::ShowEarlier => self.show_earlier = true,
                        ConnectionsEvent::HideEarlier => self.show_earlier = false,
                        ConnectionsEvent::ClearFlash { key } => clear_flash(&mut self.flash, &key),
                    }
                }
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?,
                redirect,
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<bilibi_ui::page::Subscription> {
        let mut subscriptions = vec![self.pages.access.subscribe_connections()];
        if let Some(viewer) = &self.viewer {
            subscriptions.push(self.pages.access.subscribe_liveness(viewer));
        }
        subscriptions
    }
}
