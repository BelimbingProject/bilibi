//! Approval email notifications and per-account email preferences.
//!
//! Writes minimal, link-only approval emails that a notice carries
//! (`Notice::email`): they are queued in the approval transaction and written
//! when the job runs. Every email points to the signed-in shared
//! review page (`/workflow/approvals/{id}`), never to an unauthenticated
//! one-click decision URL, so every approval guard (authenticated identity,
//! step-up 2FA, self-approval refusal, single-step-per-person enforcement,
//! required rejection reason and full audit trail) stays enforced on `/workflow/approvals/{id}`.
use crate::Engine;
use bilibi_agent_api::{OperationClient, OperationFuture, ReadHandler, WriteHandler};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::{EmailWriter, Letter, LetterFuture, Recipient, EMAIL};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{
    Definition, Editor, ScopeKind, Setting, Target, TenantAdmin, ValueType, DEFINITIONS,
    TENANT_ADMIN,
};
use bilibi_templates::{
    Audience, DefaultText, Output, Slot, Template, Templates, Value as TemplateValue, Variable,
    CATALOGUE,
};
use bilibi_tenancy::{Channel, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_postgres::Transaction;

/// Global, tenant and per-user boolean setting for approval notification emails.
pub const EMAIL_NOTIFICATIONS: &str = "workflow.approvals.email_notifications";
/// Editable wording template for approval request emails (`base/templates`).
pub const EMAIL_TEMPLATE: &str = "base.workflow.approval_requested";
/// Agent API read operation for the signed-in person's email preference.
pub const READ_PREFERENCE: &str = "base.workflow.approvals.email_preference.read";
/// Agent API write operation for the signed-in person's email preference.
pub const SET_PREFERENCE: &str = "base.workflow.approvals.email_preference.set";

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/workflow",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        EMAIL_NOTIFICATIONS,
        provenance!(),
        &Setting::Definition(Definition {
            value_type: ValueType::Boolean,
            scopes: &[ScopeKind::Global, ScopeKind::Tenant, ScopeKind::User],
            default: || json!(false),
            nullable: false,
            encrypted: false,
            minimum: None,
            maximum: None,
            validator: None,
            editor: Some(Editor {
                group: "Workflow",
                label: "Email approval notifications",
                help: "Also email assigned approvers a decision link. Users can override this on Waiting for my approval.",
                capability: None,
                reveal_duration_ms: 5_000,
            }),
        }),
    )
}
inventory::submit! {
    Contribution::new(TENANT_ADMIN, EMAIL_NOTIFICATIONS, provenance!(), &TenantAdmin)
}

const TEMPLATE_ALL: &[&str] = &[
    "subject",
    "intro",
    "reassigned_line",
    "escalated_line",
    "reminder_line",
    "link_label",
];
inventory::submit! {
    Contribution::new(
        CATALOGUE,
        EMAIL_TEMPLATE,
        provenance!(),
        &Template {
            key: EMAIL_TEMPLATE,
            label: "Approval request email",
            audience: Audience::Staff,
            outputs: &[Output::PlainText],
            slots: &[
                Slot::subject(),
                Slot::text("intro", "Opening line"),
                Slot::text("reassigned_line", "Line when approval responsibility changed"),
                Slot::text("escalated_line", "Line when the approval was escalated"),
                Slot::text("reminder_line", "Line for a waiting reminder"),
                Slot::text("link_label", "Text before the link"),
            ],
            variables: &[
                Variable::text("request_label", "Request title", "Expense claim #42", TEMPLATE_ALL),
                Variable::text("stage_label", "Waiting stage", "Manager review", TEMPLATE_ALL),
            ],
            base_language: "en",
            defaults: &[DefaultText {
                language: "en",
                version: "1",
                slots: &[
                    ("subject", "Approval needed: {{request_label}}"),
                    (
                        "intro",
                        "{{request_label}} is waiting for your approval at {{stage_label}}.",
                    ),
                    ("reassigned_line", "Approval responsibility changed."),
                    ("escalated_line", "This approval was escalated to you."),
                    (
                        "reminder_line",
                        "Reminder: this approval is waiting for your decision.",
                    ),
                    ("link_label", "Review and decide, signed in:"),
                ],
            }],
        },
    )
}

#[derive(Clone)]
pub(crate) struct MailerServices {
    pub templates: Arc<Templates>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub origin: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EmailReason {
    Activated,
    Reassigned,
    Escalated,
    Reminder,
}

impl EmailReason {
    const ALL: [Self; 4] = [
        Self::Activated,
        Self::Reassigned,
        Self::Escalated,
        Self::Reminder,
    ];

    /// The notice email this is, for `Notice::email`.
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Activated => "approval_activated",
            Self::Reassigned => "approval_reassigned",
            Self::Escalated => "approval_escalated",
            Self::Reminder => "approval_reminder",
        }
    }

    fn slot(self) -> Option<&'static str> {
        match self {
            Self::Activated => None,
            Self::Reassigned => Some("reassigned_line"),
            Self::Escalated => Some("escalated_line"),
            Self::Reminder => Some("reminder_line"),
        }
    }

    fn omitted(self) -> &'static [&'static str] {
        match self {
            Self::Activated => &["reassigned_line", "escalated_line", "reminder_line"],
            Self::Reassigned => &["escalated_line", "reminder_line"],
            Self::Escalated => &["reassigned_line", "reminder_line"],
            Self::Reminder => &["reassigned_line", "escalated_line"],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EmailPreference {
    Default,
    On,
    Off,
}
impl EmailPreference {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::On => "on",
            Self::Off => "off",
        }
    }
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "default" => Ok(Self::Default),
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            _ => Err(Error::Invalid),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct EmailPreferenceView {
    pub mode: String,
    pub effective: bool,
    pub workspace_default: bool,
    /// The person gets every notification by email and set nothing for
    /// approvals, so approvals are emailed whatever the workspace default is.
    pub every_notification: bool,
}

impl Engine {
    pub(crate) async fn approval_email_preference(
        &self,
        db: &mut Db,
        scope: &Scope,
    ) -> Result<EmailPreferenceView> {
        let client = db.get_mut().await?;
        let sql = client.transaction().await?;
        let view = self.approval_email_preference_on(&sql, scope).await?;
        sql.commit().await?;
        Ok(view)
    }

    pub(crate) async fn approval_email_preference_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
    ) -> Result<EmailPreferenceView> {
        let scope = self.live(sql, scope).await?;
        bilibi_authz::authorize_key(sql, &scope, crate::approval_web::VIEW).await?;
        if scope.user() <= 0 || scope.principal().is_some() {
            return Err(Error::Forbidden);
        }
        let settings = self.approval.settings.as_ref().ok_or(Error::Internal)?;
        let user = settings
            .get(
                sql,
                &scope,
                Target::User { company: None },
                EMAIL_NOTIFICATIONS,
            )
            .await?;
        let workspace = settings
            .get(sql, &scope, Target::Tenant, EMAIL_NOTIFICATIONS)
            .await?;
        let every_notification = !user.overridden
            && self
                .approval
                .notices
                .as_ref()
                .ok_or(Error::Internal)?
                .chose(sql.client(), scope.tenant(), scope.user(), EMAIL)
                .await?;
        let effective = user.value.as_bool().unwrap_or(false) || every_notification;
        let workspace_default = workspace.value.as_bool().unwrap_or(false);
        let mode = if user.overridden {
            if effective {
                EmailPreference::On
            } else {
                EmailPreference::Off
            }
        } else {
            EmailPreference::Default
        };
        Ok(EmailPreferenceView {
            mode: mode.as_str().into(),
            effective,
            workspace_default,
            every_notification,
        })
    }

    pub(crate) async fn set_approval_email_preference_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        mode: EmailPreference,
    ) -> Result<EmailPreferenceView> {
        let scope = self.live(tx.sql(), scope).await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, crate::approval_web::VIEW).await?;
        if scope.user() <= 0
            || scope.principal().is_some()
            || scope.impersonator().is_some()
            || scope.channel() == Channel::Job
        {
            return Err(Error::Forbidden);
        }
        let settings = self.approval.settings.as_ref().ok_or(Error::Internal)?;
        let own = Target::User { company: None };
        match mode {
            EmailPreference::Default => {
                settings
                    .delete(tx, &scope, own, EMAIL_NOTIFICATIONS)
                    .await?;
            }
            EmailPreference::On => {
                settings
                    .put(tx, &scope, own, EMAIL_NOTIFICATIONS, json!(true))
                    .await?;
            }
            EmailPreference::Off => {
                settings
                    .put(tx, &scope, own, EMAIL_NOTIFICATIONS, json!(false))
                    .await?;
            }
        }
        self.approval_email_preference_on(tx.sql(), &scope).await
    }
}

struct ApprovalEmails(Arc<Engine>);

pub(crate) fn register_emails(engine: Arc<Engine>) -> bilibi_module_registry::Result<()> {
    let notices = engine.approval.notices.clone().ok_or_else(|| {
        bilibi_module_registry::RegistryError::Service("approval notices unbound".into())
    })?;
    let writer = Arc::new(ApprovalEmails(engine));
    for reason in EmailReason::ALL {
        notices.register_email(reason.kind(), writer.clone())?;
    }
    Ok(())
}

impl EmailWriter for ApprovalEmails {
    fn write<'a>(
        &'a self,
        db: &'a mut Db,
        recipient: Recipient<'a>,
        kind: &'a str,
        record: i64,
    ) -> LetterFuture<'a> {
        Box::pin(async move {
            let reason = EmailReason::ALL
                .into_iter()
                .find(|reason| reason.kind() == kind)
                .ok_or(Error::Invalid)?;
            self.0
                .approval_letter(db, recipient.tenant(), recipient.user(), reason, record)
                .await
        })
    }
}

impl Engine {
    /// The email about request `id` for `user`, while they want it and the
    /// request still waits for them.
    async fn approval_letter(
        &self,
        db: &mut Db,
        tenant: i64,
        user: i64,
        reason: EmailReason,
        id: i64,
    ) -> Result<Option<Letter>> {
        let settings = self.approval.settings.as_ref().ok_or(Error::Internal)?;
        let notices = self.approval.notices.as_ref().ok_or(Error::Internal)?;
        let email = self.approval.email.as_ref().ok_or(Error::Internal)?;
        let origin = email.origin.trim_end_matches('/');
        if !(origin.starts_with("https://") || origin.starts_with("http://")) {
            bilibi_module_registry::server_log!(
                Warning,
                "mail: approval email skipped for request {id}: invalid APP_ORIGIN"
            );
            return Ok(None);
        }
        let client = db.get_mut_to_read().await?;
        let Some(request) = client
            .query_opt(
                "SELECT company_id FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 AND state='awaiting'",
                &[&tenant, &id],
            )
            .await?
        else {
            return Ok(None);
        };
        // On the desk of the request's company when they reach it, else their
        // usual one: a role can be bound to one company. An approver who can
        // no longer sign in is not mailed.
        let approver = match self
            .authentication
            .authenticate_session(
                &**client,
                tenant,
                user,
                None,
                Some(request.get(0)),
                String::new(),
            )
            .await
        {
            Ok(approver) => approver,
            Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let preference = settings
            .get(
                &**client,
                &approver,
                Target::User { company: None },
                EMAIL_NOTIFICATIONS,
            )
            .await?;
        // The person's answer for approvals decides; without one, the
        // workspace's or their choice to get every notification by email.
        let enabled = preference.value.as_bool().unwrap_or(false)
            || (!preference.overridden && notices.chose(client, tenant, user, EMAIL).await?);
        if !enabled {
            return Ok(None);
        }
        let sql = client.transaction().await?;
        let item = match self.approval_detail_on(&sql, &approver, id).await {
            Ok(item) => item,
            Err(Error::Forbidden | Error::NotFound | Error::Invalid | Error::Unauthorized) => {
                return Ok(None)
            }
            Err(error) if error.is_conflict() => return Ok(None),
            Err(error) => return Err(error),
        };
        sql.commit().await?;
        let stage = item
            .request
            .stages
            .get(item.request.stage_index)
            .ok_or(Error::Invalid)?;
        let locale = email.locales.resolve(&**client, &approver, None).await?;
        let company = OrganisationId::new(item.request.company).ok();
        let values = [
            ("request_label", TemplateValue::Text(&item.label)),
            ("stage_label", TemplateValue::Text(&stage.label)),
        ];
        let wording = email
            .templates
            .wording(
                &**client,
                &approver,
                EMAIL_TEMPLATE,
                company,
                locale.locale,
                (&values, reason.omitted()),
            )
            .await?;
        let link = format!("{origin}/workflow/approvals/{id}");
        let body = if let Some(slot) = reason.slot() {
            format!(
                "{}\n{}\n\n{}\n{link}\n",
                wording["intro"], wording[slot], wording["link_label"]
            )
        } else {
            format!(
                "{}\n\n{}\n{link}\n",
                wording["intro"], wording["link_label"]
            )
        };
        Ok(Some(Letter {
            subject: wording["subject"].clone(),
            body,
            link: Some(link),
        }))
    }
}

struct PreferenceRead {
    engine: OnceLock<Arc<Engine>>,
}
struct PreferenceWrite {
    engine: OnceLock<Arc<Engine>>,
}
static READ_HANDLER: PreferenceRead = PreferenceRead {
    engine: OnceLock::new(),
};
static WRITE_HANDLER: PreferenceWrite = PreferenceWrite {
    engine: OnceLock::new(),
};

pub(crate) fn bind(engine: Arc<Engine>) -> bilibi_module_registry::Result<()> {
    READ_HANDLER.engine.set(engine.clone()).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate approval email preference read".into(),
        )
    })?;
    WRITE_HANDLER.engine.set(engine).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate approval email preference write".into(),
        )
    })?;
    Ok(())
}

impl ReadHandler for PreferenceRead {
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    fn requires_transaction(&self) -> bool {
        true
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.engine.get().ok_or(Error::Internal)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            let view = engine.approval_email_preference_on(sql, scope).await?;
            Ok(json!(view).into())
        })
    }
}

impl WriteHandler for PreferenceWrite {
    fn owner(&self) -> &'static str {
        "base/workflow"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/workflow/approvals"))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.engine.get().ok_or(Error::Internal)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            let mode = EmailPreference::parse(input["mode"].as_str().ok_or(Error::Invalid)?)?;
            let current = engine.approval_email_preference_on(sql, scope).await?;
            if scope.impersonator().is_some()
                || scope.principal().is_some()
                || scope.channel() == Channel::Job
            {
                return Err(Error::Forbidden.into());
            }
            let every_notification = engine
                .approval
                .notices
                .as_ref()
                .ok_or(Error::Internal)?
                .chose(sql.client(), scope.tenant(), scope.user(), EMAIL)
                .await?;
            let effective = match mode {
                EmailPreference::Default => current.workspace_default || every_notification,
                EmailPreference::On => true,
                EmailPreference::Off => false,
            };
            Ok(json!({
                "summary": match mode {
                    EmailPreference::Default => "Follow workspace approval email setting",
                    EmailPreference::On => "Always email waiting approval notifications",
                    EmailPreference::Off => "Do not email waiting approval notifications",
                },
                "current": current,
                "after": {
                    "mode": mode.as_str(),
                    "effective": effective,
                    "workspace_default": current.workspace_default,
                }
            })
            .into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let engine = self.engine.get().ok_or(Error::Internal)?;
            let mode = EmailPreference::parse(input["mode"].as_str().ok_or(Error::Invalid)?)?;
            let view = engine
                .set_approval_email_preference_in(tx, scope, mode)
                .await?;
            Ok(json!(view).into())
        })
    }
}

fn preference_input_schema() -> Value {
    json!({
        "type": "object",
        "required": ["mode"],
        "properties": {
            "mode": {
                "type": "string",
                "enum": ["default", "on", "off"]
            }
        }
    })
}

static OPERATIONS: &[bilibi_agent_api::Operation] = &[
    bilibi_agent_api::Operation {
        key: READ_PREFERENCE,
        title: "Approval email preference",
        summary: "Read whether your account receives approval request emails.",
        keywords: &["approval", "email", "notification", "preference"],
        capability: crate::approval_web::VIEW,
        input: || json!({"type": "object", "properties": {}}),
        output: || json!({"type": "object"}),
        handler: bilibi_agent_api::Handler::Read(&READ_HANDLER),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
    bilibi_agent_api::Operation {
        key: SET_PREFERENCE,
        title: "Update approval email preference",
        summary: "Set whether your account receives approval request emails (default, on, or off).",
        keywords: &["approval", "email", "notification", "preference"],
        capability: crate::approval_web::VIEW,
        input: preference_input_schema,
        output: || json!({"type": "object"}),
        handler: bilibi_agent_api::Handler::SafeWrite(&WRITE_HANDLER),
        channels: bilibi_agent_api::Channels::Every,
        step_up: &[],
    },
];

static AGENT_DEFINITIONS: bilibi_agent_api::Definitions = bilibi_agent_api::Definitions {
    operations: OPERATIONS,
    guides: &[],
};

inventory::submit! {
    Contribution::new(
        bilibi_agent_api::DEFINITIONS,
        "base/workflow.approval-email-preferences",
        provenance!(),
        &AGENT_DEFINITIONS,
    )
}
