//! AI Connect at `/settings/ai-connections`.
mod events;
mod view;

use super::*;

// ---- /settings/ai-connections -------------------------------------------------

pub(super) struct ConnectionsPage {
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
    pub(in crate::web) fn new(pages: Pages, viewer: Option<Scope>) -> Result<Self> {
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
        if crate::self_service(scope).is_err() {
            return Ok(None);
        }
        let client = db.get().await?;
        let instance = Instance::resolve(&self.pages.settings, &**client).await?;
        Ok(Some(Setup {
            prompt: setup_prompt::prompt(&instance),
            address: setup_prompt::address(&instance),
            server_name: setup_prompt::server_name(&instance),
            local_only: !instance.public_address(),
            plugin: crate::offers_plugin(scope, &instance.origin),
        }))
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
