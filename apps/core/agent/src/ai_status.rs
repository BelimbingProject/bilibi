//! The status bar's AI tag and the panel it opens: the `shell.ai` embed
//! (`contributions.rs`), rendered by Web in the status bar's centre and
//! mounted as the shell panel `#app-ai`. It shows the signed-in person their
//! own AI: whether an AI app is connected, which ones and when they were last
//! used, what they read and did (each line says what it operated on: the kind
//! of record, how many and, for one record, its name as the reader's own
//! access shows it), and, when none is connected, the same prompt and address
//! `/settings/ai-connections` offers. Everything here is the
//! person's own and tenant-bound (`AgentAccess::list_connections`,
//! `Integration::own_agent_activity`), so no capability is needed; an
//! impersonating or agent session sees only that it must use its own account.
use crate::{
    setup_prompt,
    web::{html, instant, refusal, Instant, Pages},
};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_integration::{Summary, Target};
use bilibi_records::Reference;
use bilibi_system::Instance;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    ActionLink, Button, Html, StatusbarTag, Toggle,
};
use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

/// The panel lists this many of the newest requests.
const RECENT: usize = 10;
/// Maximum rows fetched after SQL drops excluded protocol/chat operations,
/// before `listed()` applies its remaining prefix rules.
const FETCH: i64 = 60;
const MANAGE: &str = "/settings/ai-connections";
/// The one page that lists every recorded request, for a reader who holds its
/// capability (`bilibi_integration::LIST`).
const ALL_ACTIVITY: &str = "/system/api-exchanges?direction=incoming";

pub(crate) struct AiStatus {
    pages: Pages,
    viewer: Option<Scope>,
    pending_permission: Option<crate::save_without_asking_ui::PendingPermission>,
}

/// Latest refusal recorded for one connection, rendered in words in the panel.
struct RefusalView {
    label: String,
    when: Instant,
}

/// One live connection as the panel lists it.
struct ConnectionView {
    id: i64,
    name: String,
    /// When it last made a request; `None` until it has.
    last_used: Option<Instant>,
    /// Latest refusal recorded for this connection; `None` if none recorded.
    last_refusal: Option<RefusalView>,
    approved_client: String,
    /// The other tenant it works in, by name; `None` in the person's own.
    working_in: Option<String>,
    enabled: bool,
    working_available: bool,
    working_tenant_ai_enabled: bool,
    toggle: Html,
    permission: &'static str,
    permission_control: Html,
}
/// One request the person's AI made, in words.
struct ActivityView {
    id: String,
    when: Instant,
    what: String,
    /// The app that made the request, with "(disconnected)" once its
    /// connection is revoked; empty when the connection is not the person's.
    app: String,
    /// A refusal or failure, in words; empty when the request succeeded.
    outcome: String,
}

#[derive(Template)]
#[template(path = "ai_status.html")]
struct AiStatusView {
    /// The rendered `StatusbarTag`.
    tag: Html,
    /// "On", "Off", or "Off in this tenant", under the panel's title.
    state_text: &'static str,
    tenant_ai_enabled: bool,
    any_direct_save: bool,
    auto_save_modal: Html,
    /// False for an impersonating or agent session, which manages nothing here.
    own_account: bool,
    connected: bool,
    connections: Vec<ConnectionView>,
    activity: Vec<ActivityView>,
    /// Only the person's own account gets the connect steps.
    show_connect: bool,
    /// The prompt and address, rendered with ids under `app-ai`.
    connect: Html,
    /// The chat page the AI tag opens beside the current page. Empty when
    /// this person cannot open AI Chat; the tag then keeps the panel.
    chat_href: String,
    /// Internet AI apps cannot reach this Bilibi: say to use a local program.
    local_only: bool,
    /// Footer links (`/ai/chat` and `/settings/ai-connections`) rendered in a cluster.
    footer_links: Vec<Html>,
    /// The link to the page listing every request, beside the activity
    /// heading; empty for a reader who cannot open it.
    all_activity_link: Html,
}

impl AiStatus {
    pub(crate) fn new(pages: Pages, viewer: Option<Scope>) -> Self {
        Self {
            pages,
            viewer,
            pending_permission: None,
        }
    }
    pub(crate) async fn view(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        // The person's own grants; a borrowed or agent session is refused.
        let (connections, own_account) = match self.pages.access.list_connections(db, scope).await {
            Ok(rows) => (rows, true),
            Err(error) => {
                refusal(error)?;
                (Vec::new(), false)
            }
        };
        let apps: HashMap<String, (String, bool)> = connections
            .iter()
            .map(|row| {
                (
                    row.id.to_string(),
                    (row.label.clone(), row.revoked_at.is_some()),
                )
            })
            .collect();
        let live: Vec<_> = connections
            .into_iter()
            .filter(|row| row.revoked_at.is_none())
            .collect();
        // One connection at a time: naming records (below) takes connections
        // of its own, so none is held across it.
        let (instance, display, tenant_ai_enabled, last_use, rows, all_activity, chat_open) = {
            let client = db.get().await?;
            let client = &**client;
            let instance = Instance::resolve(&self.pages.settings, client).await?;
            let display = self.pages.display(client, scope).await?;
            let tenant_ai_enabled =
                crate::tenant_switch::is_enabled(client, &self.pages.settings, scope.tenant())
                    .await?;
            let last_use = if own_account {
                self.pages
                    .integration
                    .own_agent_last_use(client, scope)
                    .await?
            } else {
                Default::default()
            };
            let rows = if own_account && !live.is_empty() {
                self.pages
                    .integration
                    .own_agent_activity(client, scope, FETCH, EXCLUDED_ACTIVITY_OPERATIONS)
                    .await?
            } else {
                Vec::new()
            };
            let all_activity = own_account
                && bilibi_authz::holds_proof(client, scope, bilibi_integration::LIST)
                    .await
                    .unwrap_or(false);
            let chat_open = own_account
                && bilibi_authz::holds_proof(client, scope, crate::contributions::CHAT_VIEW)
                    .await
                    .unwrap_or(false);
            (
                instance,
                display,
                tenant_ai_enabled,
                last_use,
                rows,
                all_activity,
                chat_open,
            )
        };
        let used = |id: i64| last_use.get(&id.to_string()).copied();
        let mut live = live;
        // The most recently used first, then the newest grant.
        live.sort_by(|a, b| used(b.id).cmp(&used(a.id)).then(b.id.cmp(&a.id)));
        let connections = live
            .iter()
            .map(|row| {
                let id = row.id.to_string();
                let enabled = row.enabled;
                let toggle_id = format!("app-ai-connection-{id}-toggle");
                let permission_control = Html::render(&Button {
                    id: &format!("app-ai-permission-{id}"),
                    event: "permission",
                    name: "id",
                    value: &id,
                    body: Html::text("Change"),
                    ..Button::default()
                })
                .map_err(|_| Error::Internal)?;
                Ok(ConnectionView {
                    id: row.id,
                    name: row.label.clone(),
                    last_used: used(row.id)
                        .map(|at| {
                            instant(&display, format!("app-ai-connection-{}-used", row.id), at)
                        })
                        .transpose()?,
                    last_refusal: row
                        .last_refusal
                        .as_ref()
                        .filter(|refusal| {
                            refusal.tenant == Some(scope.tenant())
                                && used(row.id).is_none_or(|at| at <= refusal.occurred_at)
                        })
                        .map(|refusal| {
                            Ok::<_, Error>(RefusalView {
                                label: crate::refusal_words(&refusal.code),
                                when: instant(
                                    &display,
                                    format!("app-ai-connection-{}-refusal-at", row.id),
                                    refusal.occurred_at,
                                )?,
                            })
                        })
                        .transpose()?,
                    approved_client: row.approved_client.clone(),
                    working_in: row.working_in.clone(),
                    enabled,
                    working_available: row.working_available,
                    working_tenant_ai_enabled: row.working_tenant_ai_enabled,
                    toggle: Html::render(&Toggle {
                        on: enabled,
                        label: &format!("{} connection", row.label),
                        id: &toggle_id,
                        event: if enabled { "switch_off" } else { "switch_on" },
                        name: "id",
                        value: &id,
                        ..Toggle::default()
                    })
                    .map_err(|_| Error::Internal)?,
                    permission: row.permission.label(),
                    permission_control,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let rows: Vec<Summary> = rows.into_iter().filter(listed).take(RECENT).collect();
        let names = self.names(db, scope, &rows).await?;
        let activity = rows
            .iter()
            .map(|row| {
                Ok(ActivityView {
                    id: row.id.clone(),
                    when: instant(
                        &display,
                        format!("app-ai-activity-{}-at", row.id),
                        row.occurred_at,
                    )?,
                    what: self.what(row, &names),
                    app: match row.connection_id.as_ref().and_then(|id| apps.get(id)) {
                        Some((name, true)) => format!("{name} (disconnected)"),
                        Some((name, false)) => name.clone(),
                        None => String::new(),
                    },
                    outcome: outcome(row),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let connected = !connections.is_empty();
        let any_working_enabled = connections
            .iter()
            .any(|connection| connection.enabled && connection.working_tenant_ai_enabled);
        let any_working_tenant_off = connections
            .iter()
            .any(|connection| connection.enabled && !connection.working_tenant_ai_enabled);
        let any_direct_save = connections.iter().any(|connection| {
            connection.enabled
                && connection.working_available
                && connection.working_tenant_ai_enabled
                && connection.permission != bilibi_tenancy::AgentPermission::Review.label()
        });
        let all_blocked_by_tenant_off = (!tenant_ai_enabled && !any_working_enabled)
            || (any_working_tenant_off && !any_working_enabled);
        let tag_title = if !own_account {
            "AI bots are connected from your own account".to_owned()
        } else if any_direct_save {
            "An AI Connect app can save without review. Open to manage permissions.".to_owned()
        } else if connections.iter().any(|connection| {
            connection.enabled
                && connection.working_tenant_ai_enabled
                && !connection.working_available
        }) {
            crate::save_without_asking_ui::UNAVAILABLE.to_owned()
        } else if any_working_enabled {
            "One or more AI Connect apps are on. Open to manage them.".to_owned()
        } else if !tenant_ai_enabled {
            "An administrator turned AI Connect off in this tenant.".to_owned()
        } else if any_working_tenant_off {
            "An administrator turned AI Connect off where your AI bot is working.".to_owned()
        } else {
            "AI is off. Open to switch on a connection.".to_owned()
        };
        let auto_save_modal = match &self.pending_permission {
            Some(pending) => {
                crate::save_without_asking_ui::render_modal("app-ai-permission", pending)?
            }
            None => Html::EMPTY,
        };
        let prompt = own_account.then(|| setup_prompt::prompt(&instance));
        let address = setup_prompt::address(&instance);
        let render = |rendered: askama::Result<Html>| rendered.map_err(|_| Error::Internal);
        html(AiStatusView {
            tag: render(Html::render(&StatusbarTag {
                id: "app-ai-tag",
                label: if any_direct_save {
                    "AI · Direct save"
                } else if any_working_enabled {
                    "AI"
                } else if all_blocked_by_tenant_off {
                    "AI · Off"
                } else {
                    "AI"
                },
                title: &tag_title,
                controls: "app-ai-panel",
                state: if any_direct_save {
                    "warning"
                } else if any_working_enabled {
                    "on"
                } else {
                    "off"
                },
                quiet: !any_working_enabled,
            }))?,
            footer_links: chat_open
                .then(|| {
                    render(Html::render(&ActionLink {
                        id: "app-ai-chat",
                        icon: "chat-bubble-left-right",
                        title: "Open AI Chat",
                        href: crate::chat_web::CHAT_LIST_PATH,
                        method: "",
                        body: Html::text("AI Chat"),
                    }))
                })
                .into_iter()
                .chain([render(Html::render(&ActionLink {
                    id: "app-ai-manage",
                    icon: "manage",
                    title: "Manage AI Connect",
                    href: MANAGE,
                    method: "",
                    body: Html::text("AI Connect settings"),
                }))])
                .collect::<Result<Vec<_>>>()?,
            all_activity_link: if all_activity {
                render(Html::render(&ActionLink {
                    id: "app-ai-all-activity",
                    icon: "",
                    title: "Every request your AI made",
                    href: ALL_ACTIVITY,
                    method: "",
                    body: Html::text("All activity"),
                }))?
            } else {
                Html::EMPTY
            },
            state_text: if any_working_enabled {
                "On"
            } else if !tenant_ai_enabled {
                "Off in this tenant"
            } else if any_working_tenant_off {
                "Off in working tenant"
            } else {
                "Off"
            },
            tenant_ai_enabled,
            any_direct_save,
            auto_save_modal,
            own_account,
            connected,
            connections,
            activity,
            show_connect: prompt.is_some(),
            connect: connect_block(
                "app-ai",
                &prompt.unwrap_or_default(),
                &address,
                own_account && crate::offers_plugin(scope, &instance.origin),
            )?,
            chat_href: chat_target(db, scope, &self.pages, chat_open).await,
            local_only: !instance.public_address(),
        })
    }

    /// The names of the single records the listed requests operated on, as
    /// the reader's own access shows them: `Records::resolve` projects each
    /// kind's label field with the reader's scope and puts the record to its
    /// owner's access check, so a masked, out-of-reach, removed or unmounted
    /// record has no name here and its line says only the kind and count.
    async fn names(
        &self,
        db: &mut Db,
        scope: &Scope,
        rows: &[Summary],
    ) -> Result<HashMap<(String, String), String>> {
        let mut wanted: Vec<Reference> = Vec::new();
        for row in rows {
            for target in &row.targets {
                if let (Some(kind), Some(id), 1) = (&target.kind, &target.id, target.count) {
                    let reference = Reference::new(kind.clone(), id.clone());
                    if !wanted.contains(&reference) {
                        wanted.push(reference);
                    }
                }
            }
        }
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .pages
            .records
            .resolve(db, scope, &wanted)
            .await?
            .into_iter()
            .filter_map(|resolved| {
                Some((
                    (resolved.reference.kind, resolved.reference.id),
                    resolved.label?,
                ))
            })
            .collect())
    }

    /// One recorded request in words: "Read 12 companies", "Saved a change to
    /// Company Acme Sdn Bhd", "Prepared a change to 3 invoices for you to
    /// review". A request that recorded no record kind (one from before the
    /// kinds were recorded, or an operation no record kind owns) keeps the
    /// operation's registered title, or the generic line for its tool.
    fn what(&self, row: &Summary, names: &HashMap<(String, String), String>) -> String {
        let step = self.step(&row.operation);
        let described = self.described(&row.targets, names);
        // HTTP 200 with an error class is an MCP `isError` tool result. Saying
        // it saved or prepared the change would be false.
        if refused_tool(row) {
            return match (step, described) {
                (Step::Read, Some(what)) => format!("Did not read {what}"),
                (Step::Plan, Some(what)) => format!("Did not prepare a change to {what}"),
                (Step::Commit, Some(what)) => format!("Did not save a change to {what}"),
                (Step::Read, None) => "Did not read records".to_owned(),
                (Step::Plan, None) => "Did not prepare a change".to_owned(),
                (Step::Commit, None) => "Did not save a change".to_owned(),
                (Step::Other, _) => "Did not complete the request".to_owned(),
            };
        }
        match (step, described) {
            (Step::Read, Some(what)) => format!("Read {what}"),
            (Step::Plan, Some(what)) if outcome(row).is_empty() => {
                format!("Prepared a change to {what} for you to review")
            }
            (Step::Plan, Some(what)) => format!("Tried to prepare a change to {what}"),
            (Step::Commit, Some(what)) if outcome(row).is_empty() => {
                format!("Saved a change to {what}")
            }
            (Step::Commit, Some(what)) => format!("Tried to save a change to {what}"),
            (Step::Read, None) => self.titled(row, "Read records"),
            (Step::Plan, None) if !outcome(row).is_empty() => {
                "Tried to prepare a change".to_owned()
            }
            (Step::Plan, None) => "Prepared a change for you to review".to_owned(),
            (Step::Commit, None) if !outcome(row).is_empty() => "Tried to save a change".to_owned(),
            (Step::Commit, None) => "Saved a change".to_owned(),
            (Step::Other, _) => self.titled(row, "Read records"),
        }
    }
    /// The registered title of a called operation, an unknown key as "Ran
    /// key", `generic` for the generic tools that name no operation.
    fn titled(&self, row: &Summary, generic: &str) -> String {
        let operation = row.operation.as_str();
        let key = row
            .targets
            .first()
            .map(|target| target.operation.as_str())
            .or_else(|| {
                operation
                    .strip_prefix("/api/v1/operations/")
                    .and_then(|rest| rest.strip_suffix("/call"))
            })
            .or_else(|| (!operation.starts_with("mcp.")).then_some(operation));
        match key {
            Some(key) => match self.pages.registry.operations.get(key) {
                Some(registered) => registered.definition.title.to_owned(),
                None => format!("Ran {key}"),
            },
            None => generic.to_owned(),
        }
    }
    /// The records a request operated on, grouped by kind: "Company Acme Sdn
    /// Bhd", "12 customers", "1 invoice and 2 contacts". `None` when no
    /// operation of the request named a record kind.
    fn described(
        &self,
        targets: &[Target],
        names: &HashMap<(String, String), String>,
    ) -> Option<String> {
        let mut groups: Vec<(&str, u32, Option<&str>)> = Vec::new();
        for target in targets {
            let Some(kind) = target.kind.as_deref() else {
                continue;
            };
            match groups.iter_mut().find(|group| group.0 == kind) {
                Some(group) => {
                    group.1 += target.count;
                    group.2 = None;
                }
                None => groups.push((kind, target.count, target.id.as_deref())),
            }
        }
        let parts: Vec<String> = groups
            .into_iter()
            .map(|(kind, count, id)| {
                let (singular, plural) = self.pages.records.kind_nouns(kind);
                let name = id
                    .filter(|_| count == 1)
                    .and_then(|id| names.get(&(kind.to_owned(), id.to_owned())));
                match (count, name) {
                    (1, Some(name)) => format!("{} {name}", capitalised(&singular)),
                    (1, None) => format!("1 {singular}"),
                    (count, _) => format!("{count} {plural}"),
                }
            })
            .collect();
        match parts.as_slice() {
            [] => None,
            [only] => Some(only.clone()),
            [head @ .., last] => Some(format!("{} and {last}", head.join(", "))),
        }
    }
}

impl LiveState<Scope, Error> for AiStatus {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    let event_type = value
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .ok_or(Error::Invalid)?;
                    let parse_id = || {
                        value
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|id| id.parse::<i64>().ok())
                            .filter(|id| *id > 0)
                            .ok_or(Error::Invalid)
                    };
                    match event_type {
                        "switch_on" => {
                            let id = parse_id()?;
                            self.pages
                                .access
                                .set_enabled(request.db, request.scope, id, true)
                                .await
                                .map_err(|error| match error {
                                    crate::OAuthError::Other(error) => error,
                                    _ => Error::Forbidden,
                                })?;
                        }
                        "switch_off" => {
                            let id = parse_id()?;
                            crate::connections_ops::switch_off_from_page(
                                request.db,
                                request.scope,
                                request.credential,
                                id,
                            )
                            .await?;
                        }
                        "permission" => {
                            let id = parse_id()?;
                            let app = self
                                .pages
                                .access
                                .list_connections(request.db, request.scope)
                                .await
                                .map_err(|error| match error {
                                    crate::OAuthError::Other(error) => error,
                                    _ => Error::Forbidden,
                                })?
                                .into_iter()
                                .find(|row| row.id == id && row.revoked_at.is_none())
                                .ok_or(Error::NotFound)?;
                            self.pending_permission =
                                Some(crate::save_without_asking_ui::PendingPermission::open(app));
                        }
                        "cancel_permission" => self.pending_permission = None,
                        "confirm_permission" => {
                            let level = value
                                .get("level")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default();
                            if let Some(mut pending) = self.pending_permission.take() {
                                match crate::save_without_asking_ui::confirm(
                                    &self.pages,
                                    request.db,
                                    request.scope,
                                    &mut pending,
                                    level,
                                )
                                .await?
                                {
                                    crate::save_without_asking_ui::ConfirmOutcome::Applied
                                    | crate::save_without_asking_ui::ConfirmOutcome::Gone => {}
                                    crate::save_without_asking_ui::ConfirmOutcome::Confirm(url) => {
                                        redirect = Some(url)
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Retry => {
                                        self.pending_permission = Some(pending);
                                    }
                                }
                            }
                        }
                        _ => return Err(Error::Invalid),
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
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let mut subscriptions = vec![
            self.pages.integration.subscribe_agent_activity(),
            self.pages.access.subscribe_connections(),
        ];
        if let Some(viewer) = &self.viewer {
            subscriptions.push(self.pages.access.subscribe_liveness(viewer));
        }
        subscriptions
    }
}

/// "just now", "5 min ago", "3 hours ago", "yesterday", "4 days ago".
pub(crate) fn ago(at: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(at).unwrap_or(Duration::ZERO).as_secs();
    match secs {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=7199 => "1 hour ago".to_owned(),
        7200..=86_399 => format!("{} hours ago", secs / 3600),
        86_400..=172_799 => "yesterday".to_owned(),
        172_800..=2_591_999 => format!("{} days ago", secs / 86_400),
        2_592_000..=5_183_999 => "1 month ago".to_owned(),
        _ => format!("{} months ago", secs / 2_592_000),
    }
}
/// Which part of an agent's work a recorded request was.
enum Step {
    Read,
    Plan,
    Commit,
    Other,
}
impl AiStatus {
    /// `/api/v1` records a called operation under its registry key; `/mcp`
    /// records the tool.
    fn step(&self, operation: &str) -> Step {
        match operation {
            "mcp.read" => Step::Read,
            "mcp.plan" | "agent_api.plan" => Step::Plan,
            "mcp.commit" | "agent_api.commit" => Step::Commit,
            other
                if self.pages.registry.operations.contains_key(other)
                    || (other.starts_with("/api/v1/operations/") && other.ends_with("/call")) =>
            {
                Step::Read
            }
            _ => Step::Other,
        }
    }
}
const EXCLUDED_ACTIVITY_OPERATIONS: &[&str] = &[
    "agent_api.hello",
    "agent_api.chat_next",
    "agent_api.chat_reply",
    "mcp.chat_next",
    "mcp.chat_reply",
    "mcp.review_status",
    "mcp.search",
    "mcp.describe",
    "mcp.guide",
    "mcp.hello",
    "mcp.initialize",
    "mcp.ping",
    "mcp.tools/list",
    "mcp.tools/call",
    "mcp.resources/list",
    "mcp.resources/read",
    "mcp.prompts/list",
    "mcp.prompts/get",
    "mcp.notifications/initialized",
    "mcp.invalid_request",
    "/api/v1/search",
];

#[derive(Template)]
#[template(path = "ai_status_connect.html")]
struct ConnectPrompt<'a> {
    id_prefix: &'a str,
    prompt_text: &'a str,
    address: &'a str,
    device_href: &'static str,
    manage: &'static str,
    plugin: bool,
    plugin_href: &'static str,
}

pub(crate) fn connect_block(
    id_prefix: &str,
    prompt_text: &str,
    address: &str,
    plugin: bool,
) -> Result<Html> {
    Html::render(&ConnectPrompt {
        id_prefix,
        prompt_text,
        address,
        device_href: crate::DEVICE_PAGE,
        manage: MANAGE,
        plugin,
        plugin_href: crate::PLUGIN_DOWNLOAD,
    })
    .map_err(|_| Error::Internal)
}

/// The latest conversation, or the list when there is none.
async fn chat_target(db: &mut Db, scope: &Scope, pages: &Pages, chat_open: bool) -> String {
    if !chat_open {
        return String::new();
    }
    match pages.access.list_conversations(db, scope, "", 1, 0).await {
        Ok((rows, _)) => rows
            .first()
            .map(|row| format!("{}/{}", crate::chat_web::CHAT_LIST_PATH, row.id))
            .unwrap_or_else(|| crate::chat_web::CHAT_LIST_PATH.to_owned()),
        Err(_) => crate::chat_web::CHAT_LIST_PATH.to_owned(),
    }
}

/// Whether the short list shows a request. The protocol's own rows
/// (initialize, ping, listing the tools, the `hello` check), looking an action up, reading how
/// it works and opening an app card say nothing about what the AI did for the
/// person, so they stay on the full activity page.
fn listed(row: &Summary) -> bool {
    let operation = row.operation.as_str();
    !(operation.starts_with("mcp.") && !matches!(operation, "mcp.read" | "mcp.plan" | "mcp.commit")
        || operation == "agent_api.hello"
        || operation == "agent_api.chat_next"
        || operation == "agent_api.chat_reply"
        || operation == "/api/v1/search"
        || operation.starts_with("/api/v1/guides/")
        || operation.starts_with("/api/v1/operations/") && !operation.ends_with("/call"))
}
/// An MCP tool failure is HTTP 200 with `error_class` set. An HTTP error
/// keeps the status words even when a class was also stored.
fn refused_tool(row: &Summary) -> bool {
    row.error_class.is_some() && row.response_status.is_none_or(|status| status < 400)
}
fn outcome(row: &Summary) -> String {
    if refused_tool(row) {
        return match row.error_class.as_deref() {
            Some(code) => super::refusal_words(code),
            None => "Refused".to_owned(),
        };
    }
    match row.response_status {
        Some(401) => "Sign-in needed".to_owned(),
        Some(403) => "Not allowed".to_owned(),
        Some(404) => "Not found".to_owned(),
        Some(429) => "Too many requests".to_owned(),
        Some(400..=499) => "Refused".to_owned(),
        Some(500..) => "Failed".to_owned(),
        _ => String::new(),
    }
}
fn capitalised(word: &str) -> String {
    let mut letters = word.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}
