//! The portal's own pages (ADR 16), served to a signed-in customer with its
//! `PortalScope`: the home (`/portal`), the customer's account
//! (`/portal/account`), and Core User's notifications list
//! (`/portal/notifications`), password page, authenticator page and step-up
//! prompt drawn for a customer. All ask for `PORTAL_ACCOUNT` again and read
//! only what the scope names. The pages are built from
//! the shared header, card and facts models.
use crate::{
    facade::PortalService, ACCOUNT_PATH, NOTIFICATIONS_PATH, PASSWORD_PATH, PORTAL_ACCOUNT,
    TWO_FACTOR_PATH,
};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::contributions::{Access, Embed, EmbedContext, Viewer, EMBEDS};
use bilibi_module_registry::RegistryError;
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, PanelSpec,
    },
    ActionLink, Card, Fact, Facts, Header, Html, LivePanelStack,
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};

/// The portal's title, as its top bar shows it: the site's title, or the
/// tenant's name while it has no site.
async fn title(access: &PortalService, db: &Db, portal: &PortalScope) -> Result<String> {
    Ok(access
        .site_of(db, portal)
        .await?
        .map_or_else(|| portal.scope().tenant_name.clone(), |site| site.title))
}

/// Slot name for embeds contributed onto the signed-in portal home page.
pub const HOME_SLOT: &str = "portal.home";

/// A panel another module contributes for the portal home page
/// (`EmbedContext::Portal`, `slot == "portal.home"`), discovered so Core
/// Portal imports none of its contributors. The host reauthorizes each on
/// mount, event and refresh; this only decides whether to place its anchor.
#[derive(Clone)]
pub struct HomePanel {
    anchor: String,
    embed: &'static str,
    access: Access,
}

/// Discovers contributed `portal.home` embeds in deterministic order by
/// contribution id.
pub fn home_panels() -> bilibi_module_registry::Result<Arc<[HomePanel]>> {
    let mut panels = Vec::new();
    for entry in inventory::iter::<bilibi_module_registry::Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == EMBEDS)
    {
        let embed = entry.get::<Embed>()?;
        if matches!(embed.context, EmbedContext::Portal) && embed.slot == HOME_SLOT {
            let suffix: String = Sha256::digest(entry.id.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            panels.push(HomePanel {
                anchor: format!("portal-home-panel-{suffix}"),
                embed: entry.id,
                access: embed.access,
            });
        }
    }
    panels.sort_by(|a, b| a.embed.cmp(b.embed));
    if panels.len() > PanelSpec::MAX_PER_PAGE {
        let ids: Vec<_> = panels.iter().map(|panel| panel.embed).collect();
        return Err(RegistryError::Contribution(format!(
            "{HOME_SLOT} supports at most {} embeds, found {}: {}",
            PanelSpec::MAX_PER_PAGE,
            ids.len(),
            ids.join(", ")
        )));
    }
    Ok(panels.into())
}

pub struct Pages {
    pub access: Arc<PortalService>,
    pub users: Arc<bilibi_user::UserService>,
    pub home_panels: Arc<[HomePanel]>,
}

fn render(template: &impl askama::Template) -> Result<Html> {
    Html::render(template).map_err(|_| Error::Internal)
}

/// Live state for `/portal`: renders the welcome card alongside any
/// contributed `portal.home` embeds the signed-in customer may see.
struct Home {
    access: Arc<PortalService>,
    users: Arc<bilibi_user::UserService>,
    home_panels: Arc<[HomePanel]>,
    active_panels: Vec<PanelSpec>,
}

impl Home {
    async fn view(&mut self, db: &mut Db, portal: &PortalScope) -> Result<LiveBody> {
        let scope = portal.scope();
        let title = title(&self.access, db, portal).await?;
        let (capabilities, notice) = {
            let client = db.get().await?;
            let capabilities = bilibi_authz::effective_capabilities(&**client, scope).await?;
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
            (capabilities, notice)
        };
        let viewer = Viewer {
            capabilities: &capabilities,
            operator: false,
            owner: false,
        };
        self.active_panels.clear();
        for panel in self.home_panels.iter() {
            if panel.access.portal() && panel.access.admits(&viewer) {
                self.active_panels.push(PanelSpec {
                    id: panel.anchor.clone(),
                    embed: panel.embed.to_owned(),
                    path: HashMap::from([("panel".into(), panel.anchor.clone())]),
                    query: HashMap::new(),
                });
            }
        }
        let mut body = render(&Header {
            title: Html::text(&format!("Welcome, {}", scope.user_name)),
            subtitle: "Your customer portal",
            ..Header::default()
        })?;
        let mut card = Html::text(&notice["body"]);
        // What the customer has not read yet, one step from the home.
        let unread = bilibi_user::PortalNotifications::unread(db, portal).await?;
        if unread > 0 {
            let label = match unread {
                1 => "1 unread notification".to_owned(),
                2..=99 => format!("{unread} unread notifications"),
                _ => "99+ unread notifications".to_owned(),
            };
            card.push(&render(&ActionLink {
                id: "portal-home-notifications",
                icon: "notify",
                title: "Notifications",
                // The count opens exactly what it counts.
                href: &format!("{NOTIFICATIONS_PATH}?filter=unread"),
                body: Html::text(&label),
                ..ActionLink::default()
            })?);
        }
        card.push(&render(&ActionLink {
            id: "portal-home-account",
            icon: "user-circle",
            title: "My account",
            href: ACCOUNT_PATH,
            body: Html::text("My account"),
            ..ActionLink::default()
        })?);
        let welcome = render(&Card {
            id: "portal-home-welcome",
            body: card,
            ..Card::default()
        })?;
        let panel_ids: Vec<&str> = self
            .active_panels
            .iter()
            .map(|panel| panel.id.as_str())
            .collect();
        body.push(&render(&LivePanelStack {
            parts: &[welcome],
            panel_ids: &panel_ids,
        })?);
        let html = render(&bilibi_ui::Page {
            id: "portal-home-page",
            variant: bilibi_ui::PageVariant::Detail,
            body,
            ..bilibi_ui::Page::default()
        })?;
        Ok(LiveBody {
            html: html.as_str().to_owned(),
            ..LiveBody::default()
        })
    }
}

impl LiveState<PortalScope, Error> for Home {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, PortalScope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if matches!(request.input, LiveInput::Event(_)) {
                return Err(Error::Invalid);
            }
            self.view(request.db, request.scope).await
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        self.active_panels.clone()
    }
    // The unread line follows a notification as it arrives or is read.
    fn subscriptions(&mut self) -> Vec<bilibi_ui::page::Subscription> {
        vec![self.users.notifications.subscribe()]
    }
}

impl Pages {
    /// Live portal pages: `/portal` (home, mounting contributed `portal.home`
    /// embeds), and Core User's password page, authenticator setup and
    /// step-up prompt drawn for a customer.
    async fn live(
        &self,
        db: &Db,
        request: &PageRequest<'_, PortalScope>,
        portal: &PortalScope,
    ) -> Result<Option<Box<dyn LiveState<PortalScope, Error>>>> {
        Ok(match request.operation {
            "notifications" => Some(Box::new(bilibi_user::PortalNotifications::new(
                self.users.clone(),
                request.query,
            )?)),
            "home" => Some(Box::new(Home {
                access: self.access.clone(),
                users: self.users.clone(),
                home_panels: self.home_panels.clone(),
                active_panels: Vec::new(),
            })),
            "password" => Some(Box::new(bilibi_user::PortalPassword::new(
                self.users.clone(),
            ))),
            "two_factor" => Some(Box::new(
                bilibi_user::PortalTwoFactor::new(
                    db,
                    self.users.clone(),
                    portal,
                    &title(&self.access, db, portal).await?,
                    request.query,
                )
                .await?,
            )),
            "setup_two_factor" => Some(Box::new(
                bilibi_user::PortalSetupPrompt::new(
                    db,
                    self.users.clone(),
                    portal,
                    &title(&self.access, db, portal).await?,
                    request.query,
                )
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
    async fn account(&self, db: &Db, portal: &PortalScope) -> Result<Html> {
        let scope = portal.scope();
        let company = self.company(db, portal).await?;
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
        // The current password proves the holder, as on the staff page.
        card.push(&render(&ActionLink {
            id: "portal-account-password",
            icon: "key",
            title: "Change my password",
            href: PASSWORD_PATH,
            body: Html::text("Change my password"),
            ..ActionLink::default()
        })?);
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
            "password" => Some("Change my password"),
            "notifications" => Some("Notifications"),
            "two_factor" => Some("Authenticator app"),
            "setup_two_factor" => Some("Set up 2FA to continue"),
            "confirm" => Some("Confirm it is you"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, PortalScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            self.authorize(request.db, portal).await?;
            if let Some(mut state) = self.live(request.db, &request, portal).await? {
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
            if !matches!(
                request.operation,
                "home"
                    | "notifications"
                    | "password"
                    | "two_factor"
                    | "setup_two_factor"
                    | "confirm"
            ) {
                return Ok(None);
            }
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            self.authorize(request.db, portal).await?;
            self.live(request.db, &request, portal).await
        })
    }
}
