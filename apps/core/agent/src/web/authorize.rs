//! Client consent at `/oauth/authorize`.
use super::*;

// ---- /oauth/authorize --------------------------------------------------------

pub(super) struct AuthorizePage {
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
    pub(in crate::web) async fn new(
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
    pub(in crate::web) async fn record_shown(&self, db: &Db, scope: &Scope) -> Result<()> {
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
    pub(in crate::web) async fn view(&self, db: &Db, scope: &Scope) -> Result<String> {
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
