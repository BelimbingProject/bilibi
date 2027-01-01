//! The authenticated chrome around a discovered page (`bilibi_ui::AppShell`,
//! `Framed`) and the shell's own preference write. Web decides what the shell
//! shows from the sealed scope: the menu through the actor's effective
//! capabilities, operator standing through the explicit proof, the theme,
//! clock and pins through the account's own preferences (Core User). Base UI
//! only renders it.
use crate::{origin, token, App, HttpError};
use askama::Template;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bilibi_base::{authz, menu, tenancy};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_module_registry::contributions::{Access, Embed, EmbedContext, Viewer, EMBEDS};
use bilibi_security::Scope;
use bilibi_ui::page::{PageRequest, PageService};
use bilibi_ui::{
    page::PageChrome, AppShell, CompanyChoice, DisplayPreferences, Framed, Html, Instant,
    InstantView, NavNode, ShellContext, StandaloneReview, TenantChoice,
};
use bilibi_user::{ChoiceRefusal, PreferenceError, Presentation};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

#[derive(Template)]
#[template(
    source = r#"<div id="app-user-session-security" class="mb-2 border-b border-line pb-2">{% if first %}<p id="app-user-previous-sign-in">No earlier sign-in on record</p>{% else %}<p id="app-user-previous-sign-in" class="break-words"><span class="text-muted">Previous sign-in:</span> {{ at|safe }} · {{ device }}{% if !ip.is_empty() %} · <span class="text-muted">IP address</span> <span class="tabular-nums">{{ ip }}</span>{% endif %}{% if !place.is_empty() %} · {{ place }}{% endif %}</p>{% endif %}<a id="app-user-sessions" href="/settings/sessions" class="ui-menu-item mt-1 inline-flex items-center gap-1 text-link hover:underline">Your sessions</a></div>"#,
    ext = "html"
)]
struct AccountSessionSecurity {
    first: bool,
    at: Html,
    device: String,
    ip: String,
    place: String,
}

fn account_session_security(
    previous: Option<bilibi_base::session::PreviousSignIn>,
    display: &bilibi_base::datetime::DisplayContext,
) -> Result<Html> {
    let (first, at, device, ip, place) = match previous {
        Some(previous) => {
            let at =
                jiff::Timestamp::try_from(previous.signed_in_at).map_err(|_| Error::Internal)?;
            let rendered = display.render(
                at,
                bilibi_base::datetime::Format::DateTime,
                bilibi_base::datetime::Precision::Minute,
            );
            let instant = Instant::new(
                &rendered.iso,
                &rendered.text,
                &rendered.company,
                &rendered.utc,
                rendered.mode.as_str(),
            );
            (
                false,
                Html::render(&InstantView {
                    id: "app-user-previous-sign-in-at",
                    instant: &instant,
                })
                .map_err(|_| Error::Internal)?,
                bilibi_base::session::client_name(previous.user_agent.as_deref()),
                previous.ip_address.unwrap_or_default(),
                previous.place.unwrap_or_default(),
            )
        }
        None => (
            true,
            Html::EMPTY,
            String::new(),
            String::new(),
            String::new(),
        ),
    };
    Html::render(&AccountSessionSecurity {
        first,
        at,
        device,
        ip,
        place,
    })
    .map_err(|_| Error::Internal)
}

/// A rendered page body and the explicit theme to stamp on `<html>`.
pub struct Rendered {
    pub html: String,
    pub theme: &'static str,
    /// The brand the chrome was drawn under, for the document around it.
    pub brand: bilibi_ui::Brand,
    /// Digest of the shell around the body, used to tell a write that left
    /// the shell alone from one that changed it.
    pub shell_digest: String,
}

/// Whether the rendered shell connects a live socket, and the body digest
/// stamped on `#app` for initial HTTP loads so mount can skip re-rendering
/// the shell when the body matches.
#[derive(Clone, Copy)]
pub enum LiveMode<'a> {
    Static,
    Live { body_digest: Option<&'a str> },
}

/// Renders `body` inside the full shell, the chromeless framed root, or as is
/// for a public page outside a frame.
pub async fn render(
    db: &mut Db,
    app: &App,
    scope: Option<&Scope>,
    path: &str,
    chrome: PageChrome,
    live: LiveMode<'_>,
    body: &str,
    topbar_actions: Html,
) -> Result<Rendered> {
    let (live, body_digest) = match live {
        LiveMode::Static => (false, ""),
        LiveMode::Live { body_digest } => (true, body_digest.unwrap_or("")),
    };
    let presentation = match scope {
        Some(scope) => {
            crate::page_compression::form_token(&scope.csrf);
            Some(app.user.presentation(db, scope).await?)
        }
        None => None,
    };
    let preferences = presentation
        .as_ref()
        .map_or_else(DisplayPreferences::default, preferences);
    let theme = presentation.as_ref().map_or("system", |p| p.theme);
    let brand = app.branding.current(db).await;
    let html = if chrome == PageChrome::Framed {
        Framed {
            body,
            live,
            body_digest,
            tenant_id: scope.map_or(0, Scope::tenant),
            user_id: scope.map_or(0, Scope::user),
            company_id: scope.and_then(|scope| scope.current_company().map(|id| id.get())),
            preferences: &preferences,
            csrf: scope.map_or("", |scope| scope.csrf.as_str()),
            impersonating: scope.is_some_and(|scope| scope.impersonator().is_some()),
        }
        .render()
    } else if let (Some(scope), PageChrome::StandaloneReview) = (scope, chrome) {
        StandaloneReview {
            body,
            brand: &brand,
            live,
            body_digest,
            tenant_id: scope.tenant(),
            user_id: scope.user(),
            company_id: scope.current_company().map(|id| id.get()),
            preferences: &preferences,
            csrf: &scope.csrf,
            impersonating: scope.impersonator().is_some(),
        }
        .render()
    } else if let Some(scope) = scope {
        let presentation = presentation.as_ref().ok_or(Error::Internal)?;
        let display = bilibi_base::datetime::DisplayContext {
            mode: presentation.mode,
            timezone: presentation.timezone.clone(),
            locale: presentation.locale,
        };
        let context = context(
            db,
            app,
            scope,
            path,
            &brand,
            preferences,
            display,
            topbar_actions,
        )
        .await?;
        AppShell {
            context: &context,
            live,
            body_digest,
            body,
        }
        .render()
    } else {
        return Ok(Rendered {
            html: body.to_owned(),
            theme,
            brand,
            shell_digest: shell_digest(body, body),
        });
    };
    let html = html.map_err(|_| Error::Internal)?;
    let digest = shell_digest(&html, body);
    let html = stamp_shell_digest(html, &digest);
    Ok(Rendered {
        html,
        theme,
        brand,
        shell_digest: digest,
    })
}

/// A short digest of the shell around a page: the rendered document without
/// the page body or the HTTP-only body digest, so a live reply can compare the
/// shell it would send with the one the browser holds.
pub(crate) fn shell_digest(html: &str, body: &str) -> String {
    let without_body = if body.is_empty() {
        html.to_owned()
    } else {
        html.replacen(body, "", 1)
    };
    bilibi_ui::body_digest(&strip_body_digest(&without_body))
}

fn strip_body_digest(html: &str) -> String {
    let needle = " data-body-digest=\"";
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(needle) {
        out.push_str(&rest[..at]);
        let after = &rest[at + needle.len()..];
        match after.find('"') {
            Some(end) => rest = &after[end + 1..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Stamps the digest on the live root so the browser's first mount can tell
/// the socket which shell it already holds.
fn stamp_shell_digest(mut html: String, digest: &str) -> String {
    const ROOT: &str = "<div id=\"app\"";
    if let Some(at) = html.find(ROOT) {
        html.insert_str(at + ROOT.len(), &format!(" data-shell-digest=\"{digest}\""));
    }
    html
}

/// The account's theme and time display: its own saved choices over the
/// company zone.
fn preferences(presentation: &Presentation) -> DisplayPreferences {
    DisplayPreferences {
        theme: presentation.theme.into(),
        mode: presentation.mode.as_str().into(),
        timezone: presentation.timezone.clone(),
        capture_timezone: presentation.capture_timezone,
    }
}

async fn context<'a>(
    db: &'a mut Db,
    app: &'a App,
    scope: &'a Scope,
    path: &str,
    brand: &'a bilibi_ui::Brand,
    preferences: DisplayPreferences,
    display: bilibi_base::datetime::DisplayContext,
    topbar_actions: Html,
) -> Result<ShellContext<'a>> {
    let client = db.get().await?;
    let instance = bilibi_system_instance::Instance::resolve(&app.settings, &**client).await?;
    let effective = authz::effective_grants(&**client, scope).await?;
    let mut capabilities = effective.allowed;
    let menu_keys = app.menu.capability_keys();
    let keys: Vec<&str> = menu_keys.iter().copied().collect();
    let held = bilibi_company::work_keys(&**client, scope, &keys).await?;
    for key in menu_keys {
        if held.contains(key) {
            capabilities.insert(key);
        }
    }
    // Owner-only items answer the live owner proof, never a capability.
    let owner = effective.owner;
    let mut tree = app.menu.visible_staff_tree(&capabilities, owner);
    app.services
        .get::<bilibi_base::menu_order::MenuOrder>(bilibi_base::menu_order::SERVICE)?
        .orders(&**client, scope)
        .await?
        .apply(&mut tree);
    let active = active_item(&tree, path);
    // The tenant's own words for menu items (ADR 28); keys and routes stay.
    let labels = app
        .services
        .get::<bilibi_base::labels::Labels>(bilibi_base::labels::SERVICE)?
        .labels(&**client, scope)
        .await?;
    let nodes: Vec<_> = tree
        .iter()
        .map(|node| nav_node(node, active, &labels))
        .collect();
    // The tenant's standing, from the explicit operator proof only.
    let platform_operator = effective.operator
        && scope.principal().is_none()
        && scope.actor().kind() == bilibi_tenancy::AccountKind::Staff;
    // The company the session works in (`Scope::current_company`: its selected
    // live desk) and the person's other desks, both display only: a company
    // the directory cannot name never blocks an otherwise proven session, and
    // the switch proves its target again (`bilibi_user::choose_company`).
    let parties = app
        .services
        .get::<tenancy::PartyProofs>("base/tenancy.parties")?;
    let organisations = parties
        .reachable_organisations(&**client, scope)
        .await
        .unwrap_or_default();
    let (current_company, current_archived) = match scope.current_company() {
        Some(id) => match organisations
            .iter()
            .find(|organisation| organisation.id == id)
        {
            Some(organisation) => (Some(organisation.name.clone()), organisation.archived),
            None => match company_name(&parties, &**client, scope, id).await {
                Some(organisation) => (Some(organisation.name), organisation.archived),
                None => (None, false),
            },
        },
        None => (None, false),
    };
    let company_ids: Vec<i64> = organisations
        .iter()
        .map(|organisation| organisation.id.get())
        .collect();
    let image_urls = app
        .company
        .identity_image_urls(&**client, scope, &company_ids)
        .await;
    let companies: Vec<CompanyChoice> = organisations
        .into_iter()
        .map(|organisation| CompanyChoice {
            id: organisation.id.get(),
            current: Some(organisation.id) == scope.current_company(),
            archived: organisation.archived,
            name: organisation.name,
            image_url: image_urls.get(&organisation.id.get()).cloned(),
        })
        .collect();
    let tenant_wide = crate::routes::resolve(app, path.split('?').next().unwrap_or(path)).map_or(
        true,
        |(route, _)| {
            route.route.company_scope == bilibi_module_registry::contributions::CompanyScope::Tenant
        },
    );
    let company_bar = bilibi_ui::company_bar(
        current_company.as_deref(),
        current_archived,
        scope
            .current_company()
            .and_then(|company| image_urls.get(&company.get()))
            .map(String::as_str),
        &companies,
        &scope.csrf,
        path,
        tenant_wide,
    )
    .map_err(|_| Error::Internal)?;
    let tenants: Vec<TenantChoice> = app
        .user
        .tenant_choices(&**client, scope)
        .await?
        .into_iter()
        .map(|tenant| TenantChoice {
            id: tenant.id,
            name: tenant.name,
            current: tenant.current,
        })
        .collect();
    let tenant_bar = bilibi_ui::tenant_bar(&scope.tenant_name, &tenants, &scope.csrf, path)
        .map_err(|_| Error::Internal)?;
    // The warning appears only on the operator tenant, and only while it stands on
    // no primary company; a failed lookup paints no warning.
    let operator_company_missing = platform_operator
        && matches!(
            bilibi_company::platform_operator_company(&**client).await,
            Ok(None)
        );
    let (pins, local_pin_urls) = app
        .user
        .list_portable_pins_with_local(&**client, scope)
        .await?;
    let profile_image_url = app.user.profile_image_url(&**client, scope).await;
    let session_security = if scope.impersonator().is_none() {
        let sessions = app
            .services
            .get::<bilibi_base::session::Sessions>("base/session.sessions")?;
        account_session_security(sessions.previous_sign_in(&**client, scope).await?, &display)?
    } else {
        Html::EMPTY
    };
    if platform_operator {
        adopt_installation_locale(db, app, scope).await;
    }
    // A module contributes the bell through the `shell.notifications` embed,
    // the search dialog's records through `shell.search.records` and the
    // status bar's AI tag through `shell.ai`; an account an embed refuses has
    // none.
    let mut notifications = Html::default();
    let mut records = Html::default();
    let mut ai = Html::default();
    let mut diagnostics = Html::default();
    for slot in embeds(app)? {
        let rendered = match slot.embed.slot {
            "shell.notifications" => &mut notifications,
            "shell.search.records" => &mut records,
            "shell.ai" => &mut ai,
            "shell.diagnostics" => &mut diagnostics,
            _ => continue,
        };
        let result = read_shell_embed(&slot.id, async {
            if permits(db, scope, slot.embed.access).await? {
                render_embed(db, app, scope, &slot.embed).await.map(Some)
            } else {
                Ok(None)
            }
        })
        .await;
        match result {
            Ok(Some(html)) => *rendered = html,
            Ok(None) => {}
            Err(_) if slot.id == DIAGNOSTICS_TARGET => *rendered = empty_diagnostics(),
            Err(error) => return Err(error),
        }
    }
    // Display only and unlogged: the editor and its save authorize for real.
    let special =
        crate::page_search::special_access(db, app, scope, platform_operator, &capabilities)
            .await?;
    let pages = crate::page_search::pages(
        app,
        &tree,
        Viewer {
            capabilities: &capabilities,
            operator: platform_operator,
            owner,
        },
        special,
        operator_company_missing,
    );
    let served = app.user.pin_routes();
    let mut pins: Vec<_> = pins
        .into_iter()
        .filter(|pin| {
            bilibi_user::pin_route_is_served(served, &pin.url)
                && (local_pin_urls.contains(&pin.url)
                    || pages.iter().any(|page| page.href == pin.url))
        })
        .collect();
    fill_pin_icons(&app.menu, &mut pins);
    let mut pin_icons: Vec<String> = pins
        .iter()
        .filter_map(|pin| pin.icon.clone())
        .filter(|icon| bilibi_ui::Icons::is_known(icon))
        .collect();
    pin_icons.sort();
    pin_icons.dedup();
    let home = if served.contains(&"/dashboard") {
        "/dashboard"
    } else {
        "/"
    };
    let initials = scope
        .user_name
        .split_whitespace()
        .take(2)
        .filter_map(|part| part.chars().next())
        .collect::<String>()
        .to_uppercase();
    let composition = crate::composition();
    Ok(ShellContext {
        brand,
        user: &scope.user_name,
        email: &scope.email,
        tenant: &scope.tenant_name,
        tenant_id: scope.tenant(),
        user_id: scope.user(),
        current_company,
        company_id: scope.current_company().map(|id| id.get()),
        company_bar,
        user_image: Html::render(&bilibi_ui::IdentityImage::person(
            profile_image_url.as_deref(),
            &initials,
        ))
        .map_err(|_| Error::Internal)?,
        session_security,
        tenant_bar,
        platform_operator,
        operator_company_missing,
        impersonator: scope.impersonator().map(|operator| operator.name()),
        csrf: &scope.csrf,
        preferences,
        navigation: bilibi_ui::navigation(&nodes, true).map_err(|_| Error::Internal)?,
        notifications,
        ai,
        diagnostics,
        home,
        served_routes: serde_json::to_string(served).map_err(|_| Error::Internal)?,
        pins: serde_json::to_string(&pins).map_err(|_| Error::Internal)?,
        pin_icons,
        version: crate::application_version::application_version(
            instance.role,
            &composition,
            &display,
        ),
        role_badge: match instance.role {
            bilibi_system_instance::Role::Dev => Some(bilibi_ui::status_badge(
                bilibi_ui::BadgeKind::Warning,
                "Dev",
            )),
            bilibi_system_instance::Role::Staging => Some(bilibi_ui::status_badge(
                bilibi_ui::BadgeKind::Warning,
                "Staging",
            )),
            bilibi_system_instance::Role::Production => None,
        },
        can_view_software: platform_operator && capabilities.contains(bilibi_base::software::VIEW),
        topbar_actions,
        page_search: bilibi_ui::page_search(&pages, records).map_err(|_| Error::Internal)?,
    })
}

/// A company's display name for the shell, or `None` when the directory
/// cannot name it (display only, never a refusal).
async fn company_name(
    parties: &tenancy::PartyProofs,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    id: bilibi_base::party_ids::OrganisationId,
) -> Option<tenancy::NamedOrganisation> {
    parties
        .organisation_name(client, scope, id)
        .await
        .ok()
        .flatten()
}

/// One `EmbedContext::Shell` contribution and the id of the element it
/// renders: slot `shell.notifications` is `#app-notifications`,
/// `shell.search.records` is `#app-search-records` and `shell.ai` is
/// `#app-ai`. The live socket mounts it as a panel under that id, outside
/// framed pages.
pub struct ShellEmbed {
    pub id: String,
    pub embed_id: &'static str,
    pub embed: Embed,
}

pub(crate) const DIAGNOSTICS_TARGET: &str = "app-diagnostics";

/// A plain function, not an `async fn`, so `read` (a whole panel update on
/// the live path) is held once rather than twice (#965).
pub(crate) fn read_shell_embed<T, F: std::future::Future<Output = Result<T>>>(
    id: &str,
    read: F,
) -> impl std::future::Future<Output = Result<T>> {
    use futures_util::{future::Either, FutureExt};
    if id == DIAGNOSTICS_TARGET {
        Either::Left(
            tokio::time::timeout(std::time::Duration::from_secs(2), read)
                .map(|result| result.unwrap_or(Err(Error::Internal))),
        )
    } else {
        Either::Right(read)
    }
}

pub(crate) fn empty_diagnostics() -> Html {
    Html::render(&bilibi_ui::StatusbarPanel {
        id: DIAGNOSTICS_TARGET,
        align_left: true,
        ..bilibi_ui::StatusbarPanel::default()
    })
    .unwrap_or_default()
}

pub fn embeds(app: &App) -> Result<Vec<ShellEmbed>> {
    let mut found = Vec::new();
    for entry in app.services.catalog()?.entries::<Embed>(EMBEDS)? {
        let embed = *entry.get::<Embed>()?;
        if !matches!(embed.context, EmbedContext::Shell) {
            continue;
        }
        let name = embed.slot.strip_prefix("shell.").ok_or(Error::Internal)?;
        found.push(ShellEmbed {
            id: format!("app-{}", name.replace('.', "-")),
            embed_id: entry.id,
            embed,
        });
    }
    Ok(found)
}

/// The embed's access for an already proven scope: a refusal is `false`.
async fn permits(db: &Db, scope: &Scope, access: Access) -> Result<bool> {
    let base = access.base();
    if matches!(base, Access::SignedIn) {
        return Ok(true);
    }
    let client = db.get().await?;
    let client = &**client;
    let result = match base {
        Access::SignedIn | Access::StepUp { .. } => Ok(()),
        Access::Capability(key) => crate::routes::admit_capability(client, scope, &[key]).await,
        Access::Operator => tenancy::prove_operator(client, scope).await.map(|_| ()),
        Access::AnyOf(keys) => crate::routes::admit_capability(client, scope, keys).await,
        Access::Owner => tenancy::prove_owner(client, scope).await.map(|_| ()),
        // Unlogged, as this runs on every page of every person: the panel's
        // owner authorizes and logs its own read.
        Access::OperatorCapability(key) => match authz::holds(client, scope, key).await {
            Ok(true) => tenancy::prove_operator(client, scope).await.map(|_| ()),
            Ok(false) => Err(Error::Forbidden),
            Err(error) => Err(error),
        },
        // Boot pairs portal access with the portal context only.
        Access::Portal(_) => Err(Error::Forbidden),
    };
    match result {
        Ok(()) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn render_embed(db: &mut Db, app: &App, scope: &Scope, embed: &Embed) -> Result<Html> {
    let service: Arc<PageService<Scope, Error>> = app.services.get(embed.service)?;
    let empty = HashMap::new();
    let body = crate::render_fields(db, Some(scope), async |db| {
        service
            .0
            .render(PageRequest {
                db,
                operation: embed.operation,
                scope: Some(scope),
                path: &empty,
                query: &empty,
                body: &[],
                framed: false,
            })
            .await
    })
    .await?;
    // The owner rendered and escaped it, as for a page body.
    Ok(Html::raw(body.html))
}

/// The page's own menu row: an exact route, else the deepest route this path
/// sits under (a company's detail page keeps Companies current).
fn active_item(tree: &[menu::Node], path: &str) -> Option<&'static str> {
    fn walk(nodes: &[menu::Node], path: &str, best: &mut Option<(&'static str, usize)>) {
        for node in nodes {
            let item = node.item.item;
            if let Some(route) = node.route {
                let route = route.split('?').next().unwrap_or(route);
                let under = route == path
                    || route == "/"
                    || path
                        .strip_prefix(route)
                        .is_some_and(|rest| rest.starts_with('/'));
                if under && best.is_none_or(|(_, len)| route.len() > len) {
                    *best = Some((item.id, route.len()));
                }
            }
            walk(&node.children, path, best);
        }
    }
    let mut best = None;
    walk(tree, path, &mut best);
    best.map(|(id, _)| id)
}

fn nav_node(
    node: &menu::Node,
    active: Option<&str>,
    labels: &bilibi_base::labels::LabelSet,
) -> NavNode {
    let item = node.item.item;
    // The contributed icon name is used unchanged.
    let icon = item.icon.unwrap_or("square-3-stack-3d").to_owned();
    NavNode {
        id: item.id.to_owned(),
        label: labels.menu(item.id, item.label),
        icon,
        route: node.route.map(str::to_owned),
        active: active == Some(item.id),
        children: node
            .children
            .iter()
            .map(|child| nav_node(child, active, labels))
            .collect(),
    }
}

/// The session behind a write of the account's own preferences: same Origin
/// and CSRF checks as a page write.
async fn writer(
    db: &Db,
    app: &App,
    headers: &HeaderMap,
) -> std::result::Result<(String, Scope), HttpError> {
    origin(app, headers)?;
    let credential = token(headers)?;
    let scope = app.security.guard(db, &credential).await?;
    if headers.get("x-csrf-token").and_then(|h| h.to_str().ok()) != Some(scope.csrf.as_str()) {
        return Err(Error::Forbidden.into());
    }
    Ok((credential, scope))
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// A refused value is a 422 with a stable code; every other failure keeps the
/// host's own mapping.
fn refusal(error: PreferenceError, code: &str) -> std::result::Result<Response, HttpError> {
    match error {
        PreferenceError::Invalid => Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": code}),
        )),
        // The answer to a borrowed session: the shell keeps the account's
        // own choices and says why nothing changed.
        PreferenceError::Impersonating => Ok(json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "impersonating"}),
        )),
        PreferenceError::Other(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preference {
    kind: String,
    value: String,
    /// The shell's first-sign-in capture: save `local` only while nothing is stored.
    #[serde(default)]
    capture: bool,
}

/// `POST /preferences`: the shell's theme and time-display choosers. The
/// account can only change its own; replies with the saved presentation.
pub async fn save(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let (credential, scope) = writer(db, &app, &headers).await?;
    let preference: Preference = serde_json::from_slice(&body).map_err(|_| Error::Invalid)?;
    if !["theme", "timezone", "locale"].contains(&preference.kind.as_str()) {
        return Err(Error::Invalid.into());
    }
    if preference.capture && (preference.kind != "timezone" || preference.value != "local") {
        return Err(Error::Invalid.into());
    }
    let saved = if preference.capture {
        app.user
            .capture_local_time_display(db, &credential, &scope.csrf)
            .await
    } else {
        app.user
            .save_preference(
                db,
                &credential,
                &scope.csrf,
                &preference.kind,
                &preference.value,
            )
            .await
    };
    if let Err(error) = saved {
        return refusal(error, "invalid_preference");
    }
    let saved = app.user.presentation(db, &scope).await?;
    Ok(json_response(
        StatusCode::OK,
        json!({"theme": saved.theme, "mode": saved.mode.as_str(), "timezone": saved.timezone, "locale": saved.locale}),
    ))
}

/// The top bar's company switcher posts here (`templates/company_bar.html`):
/// an ordinary form with the session's CSRF secret, the chosen desk (an empty
/// value keeps the current valid desk) and the address to return to. Core User
/// proves the company is one of the account's desks and records the
/// switch; the browser then reloads that address under the new company, and
/// every other live page of the session reloads at its next event
/// (`live::Identity`). An unavailable desk answers with a flash at the same
/// address.
#[derive(Deserialize)]
pub struct CompanyForm {
    csrf: String,
    #[serde(default)]
    company: String,
    #[serde(default, rename = "return")]
    back: String,
}
pub const COMPANY_PATH: &str = "/session/company";
pub const TENANT_PATH: &str = "/session/tenant";
pub const DASHBOARD_PATH: &str = "/dashboard";
pub async fn choose_company(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<axum::extract::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    axum::Form(form): axum::Form<CompanyForm>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    use axum::response::Redirect;
    origin(&app, &headers)?;
    let credential = match token(&headers) {
        Ok(credential) => credential,
        Err(Error::Unauthorized) => return Ok(crate::auth::sign_in_redirect(&app, true)),
        Err(error) => return Err(error.into()),
    };
    let company = match form.company.trim() {
        "" => None,
        id => Some(
            id.parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or(Error::Invalid)?,
        ),
    };
    let back = crate::landing::local_path(&form.back).unwrap_or("/");
    let info = bilibi_base::audit::RequestInfo {
        ip: crate::api::client_address(
            peer.map(|axum::extract::Extension(axum::extract::ConnectInfo(peer))| peer),
            &headers,
        ),
        url: Some(COMPANY_PATH.to_owned()),
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    };
    match app
        .user
        .choose_company(db, &credential, &form.csrf, company, &info)
        .await
    {
        Ok(_) => Ok(Redirect::to(back).into_response()),
        Err(ChoiceRefusal::Unavailable) => {
            let mut response = Redirect::to(back).into_response();
            crate::auth::set_flash(&app, &mut response, crate::auth::COMPANY_UNAVAILABLE);
            Ok(response)
        }
        Err(ChoiceRefusal::Other(Error::Unauthorized)) => {
            Ok(crate::auth::sign_in_redirect(&app, true))
        }
        Err(ChoiceRefusal::Other(error)) => Err(error.into()),
    }
}

#[derive(Deserialize)]
pub struct TenantForm {
    csrf: String,
    tenant: i64,
    #[serde(default, rename = "return")]
    back: String,
    #[serde(default)]
    role: Option<i64>,
}

/// Clean registered non-parameterized workspace GET path for `back`, if any.
/// Query parameters and parameterized record paths are dropped so tenant-scoped
/// record identifiers, filters and tile URLs never cross a tenant boundary.
pub(crate) fn tenant_return_path(app: &App, back: &str) -> Option<&'static str> {
    tenant_return_route(app, back).map(|(path, _)| path)
}

fn tenant_return_route(app: &App, back: &str) -> Option<(&'static str, Access)> {
    let local = crate::landing::local_path(back.trim())?;
    let path = local.split(['?', '#']).next().unwrap_or(local);
    let (bound, _) = crate::routes::resolve(app, path).ok()?;
    if bound.route.path.contains('{')
        || bound.page.0.chrome(bound.route.operation) != PageChrome::Workspace
        || bound.page.0.redirect(bound.route.operation).is_some()
    {
        return None;
    }
    Some((bound.route.path, bound.route.access))
}

/// Resolves the page a browser should land on after switching into `scope`'s
/// tenant: the clean path of `back` when it names a non-parameterized
/// workspace GET page admitted for `scope`, otherwise `/dashboard`.
pub(crate) async fn tenant_destination(
    db: &Db,
    app: &App,
    scope: &Scope,
    back: Option<&str>,
) -> String {
    // Only explicit destination-role actions supply this marker. The normal
    // tenant switch still discards the previous page's record and filters.
    if let Some((path, requested_tenant)) =
        back.and_then(|address| address.split_once("?tenant_role="))
    {
        if requested_tenant.parse::<i64>().ok() != Some(scope.tenant()) {
            return DASHBOARD_PATH.to_owned();
        }
        if let Some(id) = path
            .strip_prefix("/authz/roles/")
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
        {
            let role_url = format!("/authz/roles/{id}");
            if let Ok((bound, _)) = crate::routes::resolve(app, &role_url) {
                if crate::routes::may_open(db, app, bound.route.access, scope).await {
                    // The role page still proves that the role is visible in
                    // this tenant and checks permission before every write.
                    return role_url;
                }
            }
        }
        return DASHBOARD_PATH.to_owned();
    }
    let Some((path, access)) = back.and_then(|back| tenant_return_route(app, back)) else {
        return DASHBOARD_PATH.to_owned();
    };
    if !crate::routes::may_open(db, app, access, scope).await {
        return DASHBOARD_PATH.to_owned();
    }
    path.to_owned()
}

/// Changes the installation-level tenant membership for this browser profile.
/// Core User rotates both browser secrets and announces the replacement session
/// so every open tab resolves its active page against the new tenant (or falls
/// back to `/dashboard` when unavailable).
pub async fn choose_tenant(
    State(app): State<App>,
    headers: HeaderMap,
    peer: Option<axum::extract::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    axum::Form(form): axum::Form<TenantForm>,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    use axum::response::Redirect;
    origin(&app, &headers)?;
    let credential = match token(&headers) {
        Ok(credential) => credential,
        Err(Error::Unauthorized) => return Ok(crate::auth::sign_in_redirect(&app, true)),
        Err(error) => return Err(error.into()),
    };
    let info = bilibi_base::audit::RequestInfo {
        ip: crate::api::client_address(
            peer.map(|axum::extract::Extension(axum::extract::ConnectInfo(peer))| peer),
            &headers,
        ),
        url: Some(TENANT_PATH.to_owned()),
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    };
    let destination = form
        .role
        .filter(|id| *id > 0)
        .map(|id| format!("/authz/roles/{id}?tenant_role={}", form.tenant))
        .or_else(|| tenant_return_path(&app, &form.back).map(str::to_owned))
        .unwrap_or_else(|| DASHBOARD_PATH.to_owned());
    match app
        .user
        .choose_tenant(db, &credential, &form.csrf, form.tenant, &info)
        .await
    {
        Ok(bilibi_user::TenantEntry::Entered(login)) => {
            let destination = match app.security.guard(db, &login.token).await {
                Ok(scope)
                    if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
                        && scope.current_company().is_none() =>
                {
                    app.user
                        .landing_route(db, &login.token)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| DASHBOARD_PATH.to_owned())
                }
                Ok(scope) => tenant_destination(db, &app, &scope, Some(&destination)).await,
                Err(_) => DASHBOARD_PATH.to_owned(),
            };
            let cookie = format!(
                "__Host-bilibi_session={}; HttpOnly; SameSite=Lax; Secure; Path=/; Max-Age=86400",
                login.token
            );
            let mut response = Redirect::to(&destination).into_response();
            response.headers_mut().insert(
                header::SET_COOKIE,
                cookie.parse().map_err(|_| Error::Internal)?,
            );
            Ok(response)
        }
        Ok(bilibi_user::TenantEntry::Challenge(login)) => {
            let mut response = Redirect::to("/login/challenge").into_response();
            crate::auth::set_pending(&app, &mut response, &login.token)?;
            crate::auth::set_return(&app, &mut response, Some(&destination));
            Ok(response)
        }
        Ok(bilibi_user::TenantEntry::Sso(public)) => {
            // A redirect from this form POST would carry the form-action CSP
            // across to the identity provider's origin and the browser would
            // abort it. A refresh is a fresh navigation, free of that rule.
            let start = format!("/login/sso/{public}/start");
            let mut response = (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                format!(
                    "<!doctype html><title>Company sign-in</title><a href=\"{start}\">Continue to company sign-in</a>"
                ),
            )
                .into_response();
            response.headers_mut().insert(
                header::REFRESH,
                format!("0; url={start}")
                    .parse()
                    .map_err(|_| Error::Internal)?,
            );
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                "no-store".parse().map_err(|_| Error::Internal)?,
            );
            crate::auth::set_tenant_entry(&app, &mut response, form.tenant)?;
            crate::auth::set_return(&app, &mut response, Some(&destination));
            Ok(response)
        }
        Ok(bilibi_user::TenantEntry::Reauthenticate { tenant, provider }) => {
            let location =
                provider.map_or_else(|| "/login".into(), |public| format!("/login?sso={public}"));
            let mut response = Redirect::to(&location).into_response();
            crate::auth::set_tenant_entry(&app, &mut response, tenant)?;
            crate::auth::set_return(&app, &mut response, Some(&destination));
            Ok(response)
        }
        Err(bilibi_user::TenantChoiceRefusal::Unavailable) => {
            let mut response = Redirect::to(DASHBOARD_PATH).into_response();
            crate::auth::set_flash(&app, &mut response, crate::auth::TENANT_UNAVAILABLE);
            Ok(response)
        }
        Err(bilibi_user::TenantChoiceRefusal::EntryPolicy) => {
            let mut response = Redirect::to(DASHBOARD_PATH).into_response();
            crate::auth::set_flash(&app, &mut response, crate::auth::TENANT_ENTRY_POLICY);
            Ok(response)
        }
        Err(bilibi_user::TenantChoiceRefusal::Other(Error::Unauthorized)) => {
            Ok(crate::auth::sign_in_redirect(&app, true))
        }
        Err(bilibi_user::TenantChoiceRefusal::Other(error)) => Err(error.into()),
    }
}
/// The account's pins for a client that must refresh: the shell renders the
/// same list into `data-pins`.
pub async fn pins(
    State(app): State<App>,
    headers: HeaderMap,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let scope = app.security.guard(db, &token(&headers)?).await?;
    let pins = visible_api_pins(db, &app, &scope).await?;
    Ok(json_response(StatusCode::OK, json!({"pins": pins})))
}

async fn visible_api_pins(db: &Db, app: &App, scope: &Scope) -> Result<Vec<bilibi_user::Pin>> {
    let served = app.user.pin_routes();
    let (pins, local_pin_urls) = {
        let client = db.get().await?;
        app.user
            .list_portable_pins_with_local(&**client, scope)
            .await?
    };
    let carried: Vec<&str> = pins
        .iter()
        .filter(|pin| {
            bilibi_user::pin_route_is_served(served, &pin.url) && !local_pin_urls.contains(&pin.url)
        })
        .map(|pin| pin.url.as_str())
        .collect();
    let allowed = crate::page_search::permitted_static_routes(db, app, scope, &carried).await?;
    let mut pins: Vec<_> = pins
        .into_iter()
        .filter(|pin| {
            bilibi_user::pin_route_is_served(served, &pin.url)
                && (local_pin_urls.contains(&pin.url) || allowed.contains(&pin.url))
        })
        .collect();
    fill_pin_icons(&app.menu, &mut pins);
    Ok(pins)
}

fn fallback_pin_icon(menu: &menu::Menu, url: &str) -> Option<String> {
    let path = url.split('?').next().unwrap_or(url);
    menu.items().iter().find_map(|entry| {
        let route = entry.item.route?;
        let icon = entry.item.icon?;
        (path == route).then(|| icon.to_owned())
    })
}

fn fill_pin_icons(menu: &menu::Menu, pins: &mut [bilibi_user::Pin]) {
    for pin in pins {
        if pin.icon.as_deref().is_none_or(str::is_empty) {
            pin.icon = fallback_pin_icon(menu, &pin.url);
        }
    }
}

#[derive(Deserialize)]
struct FeedbackDraft {
    kind: String,
    #[serde(default)]
    area: String,
    summary: String,
    #[serde(default)]
    details: String,
}

/// `POST /api/feedback`: lets any signed-in user send feedback from the
/// status-bar version popover into the operator's private Feedback inbox.
pub async fn submit_feedback(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    let mut unit = app.pool.open();
    let db = &mut unit;
    let (_credential, scope) = writer(db, &app, &headers).await?;
    let Ok(draft) = serde_json::from_slice::<FeedbackDraft>(&body) else {
        return Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_parameters"}),
        ));
    };
    let boundary = app
        .services
        .get::<bilibi_database::MutationBoundary>("base/database.mutations")
        .map_err(|_| Error::Internal)?;
    let composition = crate::composition();
    let app_version = match composition.commit {
        Some(commit) => format!(
            "v{} ({})",
            composition.version,
            &commit[..commit.len().min(7)]
        ),
        None => format!("v{}", composition.version),
    };
    match bilibi_base::system::feedback::submit(
        db,
        &boundary,
        &scope,
        bilibi_base::system::feedback::NewFeedback {
            source: "human".into(),
            actor_name: scope.user_name.clone(),
            kind: draft.kind,
            area: draft.area,
            summary: draft.summary,
            details: draft.details,
            app_version,
        },
    )
    .await
    {
        Ok(id) => Ok(json_response(StatusCode::CREATED, json!({"id": id}))),
        Err(Error::Invalid) => Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_feedback"}),
        )),
        Err(error) => Err(error.into()),
    }
}

#[derive(Deserialize)]
struct Toggle {
    label: String,
    url: String,
    #[serde(default)]
    icon: Option<String>,
}

/// `POST /api/pins/toggle`: pins the page, or unpins it when it is pinned.
pub async fn toggle_pin(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let (credential, scope) = writer(db, &app, &headers).await?;
    let Ok(toggle) = serde_json::from_slice::<Toggle>(&body) else {
        return Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_parameters"}),
        ));
    };
    let icon = toggle
        .icon
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| fallback_pin_icon(&app.menu, &toggle.url));
    match app
        .user
        .toggle_pin(
            db,
            &credential,
            &scope.csrf,
            &toggle.label,
            &toggle.url,
            icon.as_deref(),
        )
        .await
    {
        Ok(pinned) => {
            let pins = visible_api_pins(db, &app, &scope).await?;
            Ok(json_response(
                StatusCode::OK,
                json!({"pinned": pinned, "pins": pins}),
            ))
        }
        Err(error) => refusal(error, "invalid_pin"),
    }
}

/// A pin id from the client: a positive integer or its decimal string, bare or
/// as `{"id": ..}`. Any other entry rejects the whole request, because a
/// partial reorder would leave the sidebar disagreeing with the server.
fn pin_id(entry: &serde_json::Value) -> Option<i64> {
    match entry {
        serde_json::Value::Object(map) => {
            map.get("id").filter(|id| !id.is_object()).and_then(pin_id)
        }
        serde_json::Value::Number(number) => number.as_i64().filter(|id| *id > 0),
        serde_json::Value::String(text) => text.parse::<i64>().ok().filter(|id| *id > 0),
        _ => None,
    }
}

/// `POST /api/pins/reorder`: `{"pins": [{"id": 3}, {"id": 1}]}` in the order
/// the sidebar now shows them.
pub async fn reorder_pins(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Response, HttpError> {
    // This request's unit of work (ADR 38).
    let mut unit = app.pool.open();
    let db = &mut unit;
    let (credential, scope) = writer(db, &app, &headers).await?;
    let ids = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| match value.get("pins") {
            Some(serde_json::Value::Array(entries)) => {
                entries.iter().map(pin_id).collect::<Option<Vec<_>>>()
            }
            _ => None,
        });
    let Some(ids) = ids else {
        return Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "invalid_parameters"}),
        ));
    };
    match app
        .user
        .reorder_pins(db, &credential, &scope.csrf, &ids)
        .await
    {
        Ok(()) => {
            let pins = visible_api_pins(db, &app, &scope).await?;
            Ok(json_response(StatusCode::OK, json!({"pins": pins})))
        }
        Err(error) => refusal(error, "invalid_parameters"),
    }
}

/// Once an installation locale is stored it stands; until then it is inferred
/// from the operator's primary company address on every resolve.
static LOCALE_ADOPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The inferred installation locale is persisted the first time a
/// signed-in request resolves it from the operator's address facts. Here the
/// write needs operator proof, so the first operator page that finds facts
/// and no stored locale adopts them (`Locales::adopt_inferred`), attributed
/// to that operator. Display path: any refusal or failure leaves the locale
/// inferred and is tried again on a later page.
async fn adopt_installation_locale(db: &mut Db, app: &App, scope: &Scope) {
    use std::sync::atomic::Ordering;
    if LOCALE_ADOPTED.load(Ordering::Relaxed) {
        return;
    }
    let adopt = async {
        let locales = app
            .services
            .get::<bilibi_base::locale::Locales>("base/locale.locales")?;
        let persisted = {
            let client = db.get().await?;
            locales
                .resolve_global(&**client, scope, None)
                .await?
                .persisted
        };
        if persisted {
            return Ok::<bool, Error>(true);
        }
        // Address takes a connection of its own: hold none across it.
        let Some(facts) = app
            .services
            .get::<bilibi_address::AddressService>(bilibi_address::SERVICE)?
            .platform_operator_bootstrap(db)
            .await?
        else {
            return Ok(false);
        };
        let client = db.get_mut().await?;
        let mut tx = app
            .services
            .get::<bilibi_database::MutationBoundary>("base/database.mutations")?
            .begin(client, scope.mutation_context("locale.adopt"))
            .await?;
        let adopted = locales.adopt_inferred(&mut tx, scope, &facts).await?;
        tx.commit().await?;
        Ok(adopted.is_some())
    };
    if let Ok(true) = adopt.await {
        LOCALE_ADOPTED.store(true, Ordering::Relaxed);
    }
}
