//! Approval email notifications and per-account email preferences.
//!
//! Sends minimal, link-only approval emails through `base/mail` after the
//! approval transaction commits. Every email points to the signed-in shared
//! review page (`/workflow/approvals/{id}`), never to an unauthenticated
//! one-click decision URL, so every approval guard (authenticated identity,
//! step-up 2FA, self-approval refusal, single-step-per-person enforcement,
//! required rejection reason and full audit trail) stays enforced on `/workflow/approvals/{id}`.
use crate::Engine;
use bilibi_agent_api::{OperationClient, OperationFuture, ReadHandler, WriteHandler};
use bilibi_database::{Background, Db, Error, MutationTransaction, Result};
use bilibi_mail::{Address, Mailer, Message};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::{NotificationBoundary, EMAIL};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{
    Definition, Editor, ScopeKind, Setting, Settings, Target, TenantAdmin, ValueType, DEFINITIONS,
    TENANT_ADMIN,
};
use bilibi_templates::{
    Audience, DefaultText, Output, Slot, Template, Templates, Value as TemplateValue, Variable,
    CATALOGUE,
};
use bilibi_tenancy::{Authentication, Channel, Scope};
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
    pub mailer: Arc<Mailer>,
    pub templates: Arc<Templates>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub background: Arc<Background>,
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

#[derive(Clone, Debug)]
pub(crate) struct EmailNotice {
    pub tenant: i64,
    pub company: i64,
    pub request_id: i64,
    pub request_label: String,
    pub stage_label: String,
    pub reason: EmailReason,
    pub recipients: Vec<i64>,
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
    /// Schedules approval notification emails for `notice.recipients` once `tx`
    /// commits. Delivery runs in the background so a rolled-back write sends
    /// nothing and a mail failure never blocks or rolls back approval state.
    pub(crate) fn schedule_approval_emails(
        &self,
        tx: &mut MutationTransaction<'_>,
        notice: EmailNotice,
    ) {
        if notice.recipients.is_empty() {
            return;
        }
        let (Some(settings), Some(email)) =
            (self.approval.settings.clone(), self.approval.email.clone())
        else {
            return;
        };
        let Some(notices) = self.approval.notices.clone() else {
            return;
        };
        let choices = Choices {
            authentication: self.authentication.clone(),
            settings,
            notices,
        };
        let background = email.background.clone();
        tx.after_commit(move || {
            background.spawn("approval notification emails", move |mut db| async move {
                deliver_approval_emails(&mut db, &choices, &email, &notice).await;
            });
        });
    }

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

/// What decides whether a recipient is emailed.
struct Choices {
    authentication: Arc<Authentication>,
    settings: Arc<Settings>,
    notices: Arc<NotificationBoundary>,
}

async fn deliver_approval_emails(
    db: &mut Db,
    choices: &Choices,
    email: &MailerServices,
    notice: &EmailNotice,
) {
    let origin = email.origin.trim_end_matches('/');
    if !(origin.starts_with("https://") || origin.starts_with("http://")) {
        bilibi_module_registry::server_log!(
            Warning,
            "mail: approval email skipped for request {}: invalid APP_ORIGIN",
            notice.request_id
        );
        return;
    }
    let link = format!("{origin}/workflow/approvals/{}", notice.request_id);
    for &recipient_id in &notice.recipients {
        if recipient_id <= 0 {
            continue;
        }
        let prepared =
            prepare_recipient_email(db, choices, email, notice, recipient_id, &link).await;
        // Release the pooled connection before talking to the mail transport (ADR 38).
        db.release();
        let Some(message) = prepared else {
            continue;
        };
        if let Err(error) = email
            .mailer
            .deliver_linked_for(db, notice.tenant, &message, Some(&link))
            .await
        {
            bilibi_module_registry::server_log!(
                Warning,
                "mail: approval email for request {} to account {} was not delivered: {error}",
                notice.request_id,
                recipient_id
            );
        }
    }
}

async fn prepare_recipient_email(
    db: &mut Db,
    choices: &Choices,
    email: &MailerServices,
    notice: &EmailNotice,
    recipient_id: i64,
    link: &str,
) -> Option<Message> {
    let client = db.get().await.ok()?;
    // An approver who can no longer sign in is not mailed.
    let recipient = choices
        .authentication
        .authenticate(&**client, notice.tenant, recipient_id, String::new())
        .await
        .ok()?;
    let preference = choices
        .settings
        .get(
            &**client,
            &recipient,
            Target::User { company: None },
            EMAIL_NOTIFICATIONS,
        )
        .await
        .ok()?;
    // The person's answer for approvals decides; without one, the workspace's
    // or their choice to get every notification by email.
    let enabled = preference.value.as_bool().unwrap_or(false)
        || (!preference.overridden
            && choices
                .notices
                .chose(client, notice.tenant, recipient_id, EMAIL)
                .await
                .ok()?);
    if !enabled {
        return None;
    }
    let address = Address::new(Some(&recipient.user_name), &recipient.email).ok()?;
    let locale = email
        .locales
        .resolve(&**client, &recipient, None)
        .await
        .ok()?;
    let company = OrganisationId::new(notice.company).ok();
    let values = [
        ("request_label", TemplateValue::Text(&notice.request_label)),
        ("stage_label", TemplateValue::Text(&notice.stage_label)),
    ];
    let wording = match email
        .templates
        .wording(
            &**client,
            &recipient,
            EMAIL_TEMPLATE,
            company,
            locale.locale,
            (&values, notice.reason.omitted()),
        )
        .await
    {
        Ok(wording) => wording,
        Err(error) => {
            bilibi_module_registry::server_log!(
                Warning,
                "mail: approval email wording failed for request {}: {error}",
                notice.request_id
            );
            return None;
        }
    };
    let body = if let Some(slot) = notice.reason.slot() {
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
    Some(Message::text(address, wording["subject"].clone(), body))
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
