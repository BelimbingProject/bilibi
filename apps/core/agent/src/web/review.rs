//! The browser review of one planned change (`/ai/reviews/{id}` and its frame).
use super::*;

pub(crate) struct BrowserReviewPage {
    pages: Pages,
    review: String,
    /// The App frame this card answers. The review page uses `review-card`;
    /// the chat page uses one id per open review.
    frame: String,
}

impl BrowserReviewPage {
    pub(in crate::web) fn new(pages: Pages, path: &HashMap<String, String>) -> Result<Self> {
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

    pub(in crate::web) async fn view(&self, db: &mut Db, scope: &Scope) -> Result<String> {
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

pub(super) fn oauth_error(error: OAuthError) -> Error {
    match error {
        OAuthError::Other(error) => error,
        OAuthError::TenantOff => Error::Forbidden,
        _ => Error::Unauthorized,
    }
}

pub(super) fn review_error(error: bilibi_agent_api::Error) -> Error {
    match error {
        bilibi_agent_api::Error::Backend(error) => error,
        bilibi_agent_api::Error::Forbidden => Error::Forbidden,
        bilibi_agent_api::Error::NotFound => Error::NotFound,
        bilibi_agent_api::Error::InvalidInput(_) => Error::Invalid,
        _ => Error::Internal,
    }
}

pub(super) struct BrowserReviewAuthority {
    pub(super) records: Arc<bilibi_records::Records>,
    pub(super) access: Arc<AgentAccess>,
    pub(super) claims: crate::AgentClaims,
    pub(super) tenant: i64,
    pub(super) user: i64,
    pub(super) trace: String,
    pub(super) report: Option<SelfReport>,
    pub(super) client: Option<ClientIdentity>,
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
