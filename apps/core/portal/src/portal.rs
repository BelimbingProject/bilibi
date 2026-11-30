//! The portal's own pages (ADR 16), served to a signed-in customer with its
//! `PortalScope`: the home (`/portal`), the customer's account
//! (`/portal/account`), and Core User's authenticator page and step-up
//! prompt drawn for a customer. All ask for `PORTAL_ACCOUNT` again and read
//! only what the scope names. The pages are built from
//! the shared header, card and facts models.
use crate::{facade::PortalService, ACCOUNT_PATH, PORTAL_ACCOUNT, TWO_FACTOR_PATH};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    page::{
        LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody, PageFuture, PageRequest,
    },
    ActionLink, Card, Fact, Facts, Header, Html,
};
use std::sync::Arc;

pub struct Pages {
    pub access: Arc<PortalService>,
    pub users: Arc<bilibi_user::UserService>,
}

fn render(template: &impl askama::Template) -> Result<Html> {
    Html::render(template).map_err(|_| Error::Internal)
}

impl Pages {
    /// Core User's live page for a customer: the authenticator's setup, or
    /// the step-up prompt a protected portal page sent the customer to. Both
    /// take the address to return to from the query.
    async fn two_factor(
        &self,
        db: &Db,
        request: &PageRequest<'_, PortalScope>,
        portal: &PortalScope,
    ) -> Result<Option<Box<dyn LiveState<PortalScope, Error>>>> {
        Ok(match request.operation {
            "two_factor" => Some(Box::new(
                bilibi_user::PortalTwoFactor::new(db, self.users.clone(), portal, request.query)
                    .await?,
            )),
            "confirm" => Some(Box::new(
                bilibi_user::PortalConfirm::new(db, self.users.clone(), portal, request.query)
                    .await?,
            )),
            _ => None,
        })
    }
    async fn authorize(&self, db: &Db, portal: &PortalScope) -> Result<()> {
        let client = db.get().await?;
        bilibi_authz::authorize_portal(&**client, portal, PORTAL_ACCOUNT).await
    }
    /// The company the customer signs in through, by its display name.
    async fn company(&self, db: &Db, portal: &PortalScope) -> Result<Option<String>> {
        let Some(organisation) = portal.organisation() else {
            return Ok(None);
        };
        let client = db.get().await?;
        Ok(
            bilibi_company::identity(&**client, portal.scope(), organisation.get())
                .await?
                .map(|identity| identity.display_name),
        )
    }
    async fn home(&self, db: &Db, portal: &PortalScope) -> Result<Html> {
        let scope = portal.scope();
        let title = self
            .access
            .site_of(db, portal)
            .await?
            .map_or_else(|| scope.tenant_name.clone(), |site| site.title);
        let mut body = render(&Header {
            title: Html::text(&format!("Welcome, {}", scope.user_name)),
            subtitle: "Your customer portal",
            ..Header::default()
        })?;
        let client = db.get().await?;
        let notice = self
            .access
            .templates
            .wording(
                &**client,
                scope,
                crate::wording::WELCOME_NOTICE,
                portal.organisation(),
                "en",
                (
                    &[
                        ("site_title", bilibi_templates::Value::Text(&title)),
                        ("email", bilibi_templates::Value::Text(&scope.email)),
                    ],
                    &[],
                ),
            )
            .await?;
        let mut card = Html::text(&notice["body"]);
        card.push(&render(&ActionLink {
            id: "portal-home-account",
            icon: "user-circle",
            title: "My account",
            href: ACCOUNT_PATH,
            body: Html::text("My account"),
            ..ActionLink::default()
        })?);
        body.push(&render(&Card {
            id: "portal-home-welcome",
            body: card,
            ..Card::default()
        })?);
        Ok(body)
    }
    async fn account(&self, db: &Db, portal: &PortalScope) -> Result<Html> {
        let scope = portal.scope();
        let company = self.company(db, portal).await?;
        let site = self.access.site_of(db, portal).await?;
        let mut body = render(&Header {
            title: Html::text("My account"),
            subtitle: "The details you sign in with",
            ..Header::default()
        })?;
        let mut items = vec![
            Fact {
                title: "Name",
                id: "portal-account-name",
                value: Html::text(&scope.user_name),
            },
            Fact {
                title: "Email",
                id: "portal-account-email",
                value: Html::text(&scope.email),
            },
        ];
        items.push(Fact {
            title: "Company",
            id: "portal-account-company",
            value: Html::text(company.as_deref().unwrap_or("None (private customer)")),
        });
        let mut card = render(&Facts {
            id: "portal-account-facts",
            items,
        })?;
        // Changing the password goes through the emailed reset link, which
        // proves the holder of the address as an in-place form would not.
        if site.is_some() {
            card.push(&render(&ActionLink {
                id: "portal-account-password",
                icon: "key",
                title: "Change my password",
                href: "/portal/forgot",
                body: Html::text("Change my password"),
                ..ActionLink::default()
            })?);
        }
        // A tenant may ask for an authenticator code at sign-in; this is
        // where the customer sets one up.
        card.push(&render(&ActionLink {
            id: "portal-account-two-factor",
            icon: "shield-check",
            title: "Authenticator app",
            href: TWO_FACTOR_PATH,
            body: Html::text("Authenticator app"),
            ..ActionLink::default()
        })?);
        body.push(&render(&Card {
            id: "portal-account",
            body: card,
            ..Card::default()
        })?);
        Ok(body)
    }
}

impl Page<PortalScope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "home" => Some("Home"),
            "account" => Some("My account"),
            "two_factor" => Some("Authenticator app"),
            "confirm" => Some("Confirm it is you"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, PortalScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            self.authorize(request.db, portal).await?;
            if let Some(mut state) = self.two_factor(request.db, &request, portal).await? {
                let body = state
                    .update(LiveRequest {
                        db: request.db,
                        scope: portal,
                        credential: "",
                        input: LiveInput::Refresh,
                    })
                    .await?;
                return Ok(PageBody {
                    html: body.html,
                    live: true,
                    title: None,
                });
            }
            let (id, body) = match request.operation {
                "home" => ("portal-home-page", self.home(request.db, portal).await?),
                "account" => (
                    "portal-account-page",
                    self.account(request.db, portal).await?,
                ),
                _ => return Err(Error::NotFound),
            };
            let html = render(&bilibi_ui::Page {
                id,
                variant: bilibi_ui::PageVariant::Detail,
                body,
                ..bilibi_ui::Page::default()
            })?;
            Ok(PageBody {
                html: html.as_str().to_owned(),
                live: false,
                title: None,
            })
        })
    }
    fn mount<'a>(
        &'a self,
        request: PageRequest<'a, PortalScope>,
    ) -> MountFuture<'a, PortalScope, Error> {
        Box::pin(async move {
            if !matches!(request.operation, "two_factor" | "confirm") {
                return Ok(None);
            }
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            self.authorize(request.db, portal).await?;
            self.two_factor(request.db, &request, portal).await
        })
    }
}
