//! Password-proved 2FA reset requests and the reviewed administrator reset.
use super::agent::{clear_confirmed, lock_reset_target, tell_reset, wake, Account};
use super::SETTINGS_PATH;
use crate::UserService;
use askama::Template;
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_mail::{Address, Message};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::{EmailWriter, Letter, LetterFuture, Notice, Recipient as Reader};
use bilibi_security::Scope;
use bilibi_templates::{Templates, Value as TemplateValue};
use bilibi_ui::Html;
use serde_json::{json, Value};
use std::{
    sync::{Arc, OnceLock},
    time::SystemTime,
};

pub const RESET: &str = "core.user.two_factor.reset";
pub const CAPABILITY: &str = "admin.user.two-factor-reset";
const MAX_RECIPIENTS: usize = 500;
pub(super) const RESET_BY_ADMIN_EMAIL: &str = "two_factor_reset_by_admin";
pub(super) const RESET_BY_SERVER_ADMIN_EMAIL: &str = "two_factor_reset_by_server_admin";
const RESET_REQUEST_EMAIL: &str = "two_factor_reset_request";

bilibi_step_up::declare!(
    "core/user",
    bilibi_step_up::Operation::new(RESET, "Reset another person's 2FA").always()
);

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate 2FA recovery binding".into())
    })
}

fn users() -> bilibi_agent_api::Result<&'static UserService> {
    USERS.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}

#[derive(Clone, Debug)]
pub struct RequestOutcome {
    pub created: bool,
    pub requested_at: SystemTime,
    pub recipient: String,
}

struct Recipient {
    tenant: i64,
    user: i64,
    name: String,
    email: String,
}

pub(crate) async fn installation_owner(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> Result<bool> {
    match bilibi_tenancy::prove_owner(client, scope).await {
        Ok(_) => Ok(true),
        Err(Error::Forbidden | Error::Unauthorized) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) async fn administrators(
    client: &impl tokio_postgres::GenericClient,
    tenant: i64,
) -> Result<Vec<i64>> {
    bilibi_authz::holders(client, tenant, CAPABILITY, i64::MAX).await
}

async fn notification_administrators(
    client: &impl tokio_postgres::GenericClient,
    tenant: i64,
    customer: bool,
) -> Result<Vec<i64>> {
    let reset = administrators(client, tenant).await?;
    let surface = if customer {
        "admin.portal.view"
    } else {
        crate::LIST
    };
    let list = bilibi_authz::holders(client, tenant, surface, i64::MAX).await?;
    Ok(reset
        .into_iter()
        .filter(|user| list.contains(user))
        .collect())
}

pub(crate) const OWNER_ONLY: &str = "(u.kind='customer' OR EXISTS(SELECT 1 FROM users owner JOIN user_bootstrap b ON b.tenant_id=owner.tenant_id AND b.user_id=owner.id WHERE owner.identity_id=u.identity_id) OR EXISTS(SELECT 1 FROM users other WHERE other.identity_id=u.identity_id AND other.tenant_id<>u.tenant_id AND other.deleted_at IS NULL))";

async fn owner_only(
    client: &impl tokio_postgres::GenericClient,
    tenant: i64,
    user: i64,
) -> Result<bool> {
    Ok(client
        .query_one(
            &format!("SELECT {OWNER_ONLY} FROM users u WHERE u.tenant_id=$1 AND u.id=$2"),
            &[&tenant, &user],
        )
        .await?
        .get(0))
}

async fn recipient_rows(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    owner: bool,
    admins: &[i64],
) -> Result<Vec<Recipient>> {
    let pairs: Vec<(i64, i64)> = if owner {
        tx.sql()
            .query_opt(
                "SELECT tenant_id,user_id FROM user_bootstrap WHERE id=1",
                &[],
            )
            .await?
            .map(|row| vec![(row.get(0), row.get(1))])
            .unwrap_or_default()
    } else {
        admins
            .iter()
            .copied()
            .filter(|user| *user != scope.user())
            .map(|user| (scope.tenant(), user))
            .collect()
    };
    let mut recipients = Vec::new();
    for (tenant, user) in pairs {
        if let Some(row) = tx.sql().query_opt("SELECT u.name,COALESCE(u.work_email,i.email) FROM users u JOIN user_identities i ON i.id=u.identity_id AND i.status='active' AND i.deleted_at IS NULL WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL AND NOT EXISTS(SELECT 1 FROM user_scim_users scim WHERE scim.tenant_id=u.tenant_id AND scim.user_id=u.id AND NOT scim.active)", &[&tenant,&user]).await? {
            recipients.push(Recipient { tenant, user, name: row.get(0), email: row.get(1) });
            if recipients.len() == MAX_RECIPIENTS { break; }
        }
    }
    Ok(recipients)
}

fn request_url(tenant: i64, customer: bool, user: i64) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("recoveryTenant", &tenant.to_string());
    query.append_pair("recoveryAccount", &user.to_string());
    if customer {
        format!(
            "/customer-portal?{}#customer-account-{user}",
            query.finish()
        )
    } else {
        query.append_pair("resetRequested", "open");
        format!("/users?{}", query.finish())
    }
}

/// One letter or notice can reach several readers, so it states UTC.
fn utc_time(at: SystemTime) -> Result<String> {
    let at = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    Ok(DisplayContext::anonymous()
        .render(at, Format::DateTime, Precision::Minute)
        .utc)
}

fn request_letter(
    templates: &Templates,
    origin: &str,
    account: &str,
    company: &str,
    time: &str,
    url: &str,
) -> Result<Letter> {
    let wording = templates.platform_wording(
        crate::wording::TWO_FACTOR_RESET_REQUEST,
        &[
            ("account", TemplateValue::Text(account)),
            ("company", TemplateValue::Text(company)),
            ("time", TemplateValue::Text(time)),
        ],
    )?;
    Ok(Letter {
        subject: wording["subject"].clone(),
        body: format!(
            "{}\n\n{}\n\n{origin}{url}\n",
            wording["details"], wording["closing"]
        ),
        link: None,
    })
}

/// A reset is emailed whatever the account's standing or channels.
pub(crate) fn security_email(kind: &str) -> bool {
    matches!(kind, RESET_BY_ADMIN_EMAIL | RESET_BY_SERVER_ADMIN_EMAIL)
}

/// Where a security email goes, unless the account was erased.
pub(crate) async fn security_address(
    client: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    user: i64,
) -> Result<Option<(String, String)>> {
    Ok(client
        .query_opt(
            "SELECT u.name,COALESCE(u.work_email,i.email) FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 AND u.anonymised_at IS NULL AND i.deleted_at IS NULL",
            &[&tenant, &user],
        )
        .await?
        .map(|row| (row.get(0), row.get(1))))
}

/// Sends once after commit, for an email no job can serve.
pub(super) fn send_after_commit(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    (name, address): (&str, &str),
    letter: Letter,
) {
    let Ok(address) = Address::new(Some(name), address) else {
        return;
    };
    let message = Message::text(address, letter.subject, letter.body);
    let (mailer, background) = (service.mailer.clone(), service.background.clone());
    tx.after_commit(move || {
        background.spawn("a 2FA email", move |mut db| async move {
            if let Err(error) = mailer.deliver_for(&mut db, tenant, &message).await {
                bilibi_module_registry::server_log!(
                    Warning,
                    "mail: a 2FA email was not delivered: {error}"
                );
            }
        });
    });
}

/// The 2FA emails, worded when their queued job runs.
pub(super) struct Emails {
    templates: Arc<Templates>,
    origin: String,
}

pub(crate) fn register_emails(users: &UserService) -> bilibi_module_registry::Result<()> {
    let emails = Arc::new(Emails::of(users));
    for kind in [
        RESET_BY_ADMIN_EMAIL,
        RESET_BY_SERVER_ADMIN_EMAIL,
        RESET_REQUEST_EMAIL,
    ] {
        users
            .notification_boundary
            .register_email(kind, emails.clone())?;
    }
    Ok(())
}

impl Emails {
    pub(super) fn of(users: &UserService) -> Self {
        Self {
            templates: users.templates.clone(),
            origin: users.origin.clone(),
        }
    }

    /// The packaged reset email of `kind`, which says who reset it.
    pub(super) fn reset(&self, kind: &str) -> Result<Letter> {
        let slot = if kind == RESET_BY_ADMIN_EMAIL {
            "by_admin"
        } else {
            "by_server_admin"
        };
        let wording = self
            .templates
            .platform_wording(crate::wording::TWO_FACTOR_RESET, &[])?;
        Ok(Letter {
            subject: wording["subject"].clone(),
            body: format!("{}\n\n{}{SETTINGS_PATH}\n", wording[slot], self.origin),
            link: None,
        })
    }

    /// A request that is still open, for someone who may still act on it.
    async fn request(
        &self,
        db: &mut Db,
        recipient: Reader<'_>,
        request: i64,
    ) -> Result<Option<Letter>> {
        let tenant = recipient.tenant();
        let client = db.get().await?;
        let Some(row) = client
            .query_opt(
                "SELECT r.user_id,u.name,COALESCE(u.work_email,i.email),r.company_name,r.requested_at,u.kind='customer',r.recipient_kind='installation_owner' FROM user_two_factor_reset_requests r JOIN users u ON u.tenant_id=r.tenant_id AND u.id=r.user_id JOIN user_identities i ON i.id=u.identity_id WHERE r.tenant_id=$1 AND r.id=$2 AND r.closed_at IS NULL",
                &[&tenant, &request],
            )
            .await?
        else {
            return Ok(None);
        };
        let customer: bool = row.get(5);
        let theirs = if row.get(6) {
            client
                .query_opt(
                    "SELECT 1 FROM user_bootstrap WHERE id=1 AND tenant_id=$1 AND user_id=$2",
                    &[&tenant, &recipient.user()],
                )
                .await?
                .is_some()
        } else {
            notification_administrators(&**client, tenant, customer)
                .await?
                .contains(&recipient.user())
        };
        if !theirs {
            return Ok(None);
        }
        let account = format!("{} <{}>", row.get::<_, String>(1), row.get::<_, String>(2));
        request_letter(
            &self.templates,
            &self.origin,
            &account,
            row.get(3),
            &utc_time(row.get(4))?,
            &request_url(tenant, customer, row.get(0)),
        )
        .map(Some)
    }
}

impl EmailWriter for Emails {
    fn write<'a>(
        &'a self,
        db: &'a mut Db,
        recipient: Reader<'a>,
        kind: &'a str,
        record: i64,
    ) -> LetterFuture<'a> {
        Box::pin(async move {
            match kind {
                RESET_BY_ADMIN_EMAIL | RESET_BY_SERVER_ADMIN_EMAIL => self.reset(kind).map(Some),
                _ => self.request(db, recipient, record).await,
            }
        })
    }
}

pub(crate) async fn request_in(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
) -> Result<RequestOutcome> {
    let row = tx.sql().query_one("SELECT u.identity_id,u.name,COALESCE(u.work_email,i.email),u.organisation_id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2", &[&scope.tenant(),&scope.user()]).await?;
    let identity: i64 = row.get(0);
    let name: String = row.get(1);
    let email: String = row.get(2);
    let account = format!("{name} <{email}>");
    if let Some(row) = tx.sql().query_opt("SELECT r.requested_at FROM user_two_factor_reset_requests r JOIN users u ON u.tenant_id=r.tenant_id AND u.id=r.user_id JOIN tenants t ON t.id=r.tenant_id WHERE r.identity_id=$1 AND r.closed_at IS NULL AND u.deleted_at IS NULL AND u.status='active' AND t.deleted_at IS NULL AND t.status='active' AND r.requested_at>clock_timestamp()-interval '24 hours' ORDER BY r.requested_at DESC LIMIT 1", &[&identity]).await? {
        return Ok(RequestOutcome { created: false, requested_at: row.get(0), recipient: String::new() });
    }
    let admins = administrators(tx.sql(), scope.tenant()).await?;
    let notification_admins = notification_administrators(
        tx.sql(),
        scope.tenant(),
        scope.actor().kind() == bilibi_tenancy::AccountKind::Customer,
    )
    .await?;
    let mut owner =
        owner_only(tx.sql(), scope.tenant(), scope.user()).await? || admins.contains(&scope.user());
    let mut recipients = if owner {
        Vec::new()
    } else {
        recipient_rows(tx, scope, false, &notification_admins).await?
    };
    if recipients.is_empty() {
        owner = true;
        recipients = recipient_rows(tx, scope, true, &[]).await?;
    }
    let recipient = if owner {
        recipients.first().ok_or(Error::Conflict)?.name.clone()
    } else {
        "your administrators".into()
    };
    let company_id = scope
        .current_company()
        .map(|id| id.get())
        .or_else(|| row.get::<_, Option<i64>>(3));
    let company = match company_id {
        Some(id) => tx
            .sql()
            .query_opt(
                "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &id],
            )
            .await?
            .map(|row| row.get(0))
            .unwrap_or_else(|| scope.tenant_name.clone()),
        None => scope.tenant_name.clone(),
    };
    let recipient_kind = if owner {
        "installation_owner"
    } else {
        "tenant_administrators"
    };
    let tenant = scope.tenant();
    let user = scope.user();
    let company_for_change = company.clone();
    let (request, requested_at): (i64, SystemTime) = tx.mutate(move |sql| Box::pin(async move {
        let row = sql.query_one("INSERT INTO user_two_factor_reset_requests(tenant_id,user_id,identity_id,company_name,recipient_kind) VALUES($1,$2,$3,$4,$5) RETURNING id,requested_at", &[&tenant,&user,&identity,&company_for_change,&recipient_kind]).await?;
        Ok(((row.get(0),row.get(1)),vec![Change { kind:"user_two_factor_reset_request".into(), id:row.get(0), old:json!({}), new:json!({"user_id":user,"company":company_for_change,"requested_at":row.get::<_,SystemTime>(1),"recipient":recipient_kind}) }]))
    })).await?;
    let time = utc_time(requested_at)?;
    let url = request_url(
        tenant,
        scope.actor().kind() == bilibi_tenancy::AccountKind::Customer,
        user,
    );
    let notice = Notice::new("2FA reset requested")
        .kind("two_factor_reset_request")
        .email(RESET_REQUEST_EMAIL, request)
        .icon("shield-exclamation")
        .body(format!(
            "A person requested a 2FA reset at {time}. Open the linked account for details."
        ))
        .url(&url);
    let recipient_ids: Vec<_> = recipients.iter().map(|recipient| recipient.user).collect();
    if owner && recipients[0].tenant != tenant {
        service
            .notifications
            .notify_bootstrap_owner(tx, &notice)
            .await?;
        // A job belongs to this tenant, not the owner's: their email is sent
        // once, after commit.
        for owner in recipients {
            let Ok(letter) = request_letter(
                &service.templates,
                &service.origin,
                &account,
                &company,
                &time,
                &url,
            ) else {
                continue;
            };
            send_after_commit(
                service,
                tx,
                owner.tenant,
                (&owner.name, &owner.email),
                letter,
            );
        }
    } else {
        service
            .notification_boundary
            .notify(tx, scope, &recipient_ids, &notice)
            .await?;
    }
    Ok(RequestOutcome {
        created: true,
        requested_at,
        recipient,
    })
}

async fn account(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    tenant: i64,
    user: i64,
) -> Result<(Account, bool)> {
    if scope.impersonator().is_some() {
        return Err(Error::Forbidden);
    }
    bilibi_authz::authorize_key(client, scope, CAPABILITY).await?;
    let actor_owner = if tenant == scope.tenant() {
        installation_owner(client, scope).await?
    } else {
        bilibi_tenancy::prove_owner(client, scope).await?;
        true
    };
    let row = client.query_opt("SELECT u.id,u.tenant_id,u.name,u.status='active',u.identity_id FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind IN ('staff','customer') AND u.deleted_at IS NULL", &[&tenant,&user]).await?.ok_or(Error::NotFound)?;
    let actor_identity = crate::sign_in_identity::id(client, scope.tenant(), scope.user()).await?;
    if row.get::<_, i64>(4) == actor_identity {
        return Err(Error::Forbidden);
    }
    if !actor_owner
        && (owner_only(client, tenant, user).await?
            || administrators(client, tenant).await?.contains(&user))
    {
        return Err(Error::Forbidden);
    }
    Ok((
        Account {
            id: row.get(0),
            tenant: row.get(1),
            name: row.get(2),
            active: row.get(3),
        },
        actor_owner,
    ))
}

async fn reset_in(
    service: &UserService,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    tenant: i64,
    user: i64,
) -> Result<Value> {
    // Declared `.always()`: every caller (browser, MCP, /api/v1) needs a fresh
    // proof for this exact target before anything is changed or audited.
    service
        .step_up
        .require(scope, RESET, &format!("{tenant}:{user}"))
        .await?;
    lock_reset_target(tx, tenant, user).await?;
    let (account, owner) = account(tx.sql(), scope, tenant, user).await?;
    let (ended, rows) = clear_confirmed(service, tx, &account, json!({"reset_by":if owner {"installation_owner"} else {"tenant_administrator"},"reset_by_user_id":scope.user()}), Some(scope.user())).await?;
    tell_reset(
        service,
        tx,
        &account,
        crate::wording::TWO_FACTOR_ADMIN_BODY,
        if owner {
            RESET_BY_SERVER_ADMIN_EMAIL
        } else {
            RESET_BY_ADMIN_EMAIL
        },
    )
    .await?;
    let tenant = account.tenant;
    let target = account.id;
    let service = USERS.get().cloned().ok_or(Error::Internal)?;
    tx.after_commit(move || wake(&service, tenant, target, ended));
    Ok(json!({"tenant_id":tenant,"user_id":user,"reset":true,"closed_requests":rows}))
}

pub(super) async fn close_requests(
    tx: &mut MutationTransaction<'_>,
    identity: i64,
    actor: Option<i64>,
) -> Result<usize> {
    let open = tx.sql().query_one("SELECT EXISTS(SELECT 1 FROM user_two_factor_reset_requests WHERE identity_id=$1 AND closed_at IS NULL)", &[&identity]).await?.get::<_,bool>(0);
    if !open {
        return Ok(0);
    }
    tx.mutate(move |sql| Box::pin(async move {
        let rows = sql.query("UPDATE user_two_factor_reset_requests SET closed_at=now(),closed_by_user_id=$2 WHERE identity_id=$1 AND closed_at IS NULL RETURNING id,tenant_id", &[&identity,&actor]).await?;
        let changes = rows.iter().map(|row| Change {kind:"user_two_factor_reset_request".into(),id:row.get(0),old:json!({"status":"open","tenant_id":row.get::<_,i64>(1)}),new:json!({"status":"closed","tenant_id":row.get::<_,i64>(1),"closed_by_user_id":actor})}).collect();
        Ok((rows.len(), changes))
    })).await
}

pub(crate) async fn close_membership_requests(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    tenant: i64,
    user: i64,
    actor: Option<i64>,
) -> std::result::Result<Vec<Change>, tokio_postgres::Error> {
    let rows = sql
        .query(
            "UPDATE user_two_factor_reset_requests SET closed_at=now(),closed_by_user_id=$3 WHERE tenant_id=$1 AND user_id=$2 AND closed_at IS NULL RETURNING id",
            &[&tenant, &user, &actor],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| Change {
            kind: "user_two_factor_reset_request".into(),
            id: row.get(0),
            old: json!({"status": "open", "tenant_id": tenant}),
            new: json!({"status": "closed", "tenant_id": tenant, "closed_by_user_id": actor, "reason": "membership_removed"}),
        })
        .collect())
}

#[derive(Template)]
#[template(
    source = r#"{% import "dialog.html" as dialog %}{% import "forms.html" as form %}{% call dialog::modal(id="reset-two-factor-confirm", title=consequence, cancel_event="cancel_reset_two_factor", width=bilibi_ui::ModalWidth::Compact, description="They will be signed out everywhere and emailed. They must set up 2FA again after signing in.", role="alertdialog") %}<form id="reset-two-factor-form" data-event="reset_two_factor" class="ui-form">{{ error }}{% call form::step_up(step=step_up) %}{% endcall %}</form>{% endcall %}"#,
    ext = "html"
)]
struct ResetDialog<'a> {
    consequence: &'a str,
    error: Html,
    step_up: bilibi_ui::StepUp,
}
impl UserService {
    pub async fn two_factor_reset_dialog(
        &self,
        scope: &Scope,
        name: &str,
        return_to: &str,
        error: Option<&str>,
    ) -> Result<Html> {
        let methods: Vec<bilibi_ui::ProofMethod> = self
            .step_up
            .enrolled_methods(scope)
            .await?
            .into_iter()
            .map(|method| {
                bilibi_ui::ProofMethod::new(
                    method.id,
                    method.label,
                    method.code_length,
                    method.numeric,
                )
            })
            .collect();
        let error = match error {
            Some(message) => Html::render(&bilibi_ui::Alert {
                kind: bilibi_ui::StatusKind::Error,
                id: "reset-two-factor-error",
                class: "mb-2",
                body: Html::text(message),
            })
            .map_err(|_| Error::Internal)?,
            None => Html::EMPTY,
        };
        let enrolled = !methods.is_empty();
        let impersonating = scope.impersonator().is_some();
        let setup_href = if enrolled || impersonating {
            String::new()
        } else {
            self.step_up
                .prompt(scope, return_to)
                .await
                .unwrap_or_default()
        };
        let mut step_up = bilibi_ui::StepUp::new(enrolled, setup_href).impersonating(impersonating);
        step_up.reason = "to reset another person's 2FA.".into();
        step_up.code = Html::render(&bilibi_ui::ProofInput::new(
            "reset-two-factor-code",
            "proof",
            methods,
        ))
        .map_err(|_| Error::Internal)?;
        step_up.secondary_actions = Html::render(&bilibi_ui::Button {
            id: "reset-two-factor-confirm-cancel",
            button_type: "button",
            event: "cancel_reset_two_factor",
            body: Html::text("Cancel"),
            ..bilibi_ui::Button::default()
        })
        .map_err(|_| Error::Internal)?;
        step_up.actions = Html::render(&bilibi_ui::Button {
            id: "reset-two-factor-confirm-confirm",
            button_type: "submit",
            variant: bilibi_ui::ButtonVariant::Danger,
            working: "Resetting…",
            body: Html::text("Reset 2FA"),
            ..bilibi_ui::Button::default()
        })
        .map_err(|_| Error::Internal)?;
        Html::render(&ResetDialog {
            consequence: &format!("{name}'s 2FA methods will be turned off."),
            error,
            step_up,
        })
        .map_err(|_| Error::Internal)
    }
}

pub async fn customer_reset_requests(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    tenant: i64,
    accounts: &[i64],
) -> Result<std::collections::HashMap<i64, SystemTime>> {
    if accounts.is_empty()
        || !bilibi_authz::decide(client, scope, CAPABILITY)
            .await?
            .allowed
    {
        return Ok(std::collections::HashMap::new());
    }
    if tenant != scope.tenant() {
        bilibi_tenancy::prove_owner(client, scope).await?;
    }
    Ok(client.query("SELECT r.user_id,max(r.requested_at) FROM user_two_factor_reset_requests r JOIN users u ON u.tenant_id=r.tenant_id AND u.id=r.user_id WHERE r.tenant_id=$1 AND r.user_id=ANY($2) AND r.closed_at IS NULL AND u.kind='customer' AND u.deleted_at IS NULL GROUP BY r.user_id", &[&tenant, &accounts]).await?.iter().map(|row| (row.get(0),row.get(1))).collect())
}

pub async fn recovery_customer_account(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    tenant: i64,
    user: i64,
) -> Result<Option<crate::CustomerAccount>> {
    if !customer_reset_requests(client, scope, tenant, &[user])
        .await?
        .contains_key(&user)
    {
        return Ok(None);
    }
    crate::customers::customer_account_in_tenant(client, tenant, user, false).await
}

struct Reset;
impl WriteHandler for Reset {
    fn transaction_tenant(
        &self,
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<Option<i64>> {
        Ok(Some(
            input["tenant_id"]
                .as_i64()
                .unwrap_or_else(|| scope.tenant()),
        ))
    }
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/users/{id}",
            "/user_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let user = input["user_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or(Error::Invalid)?;
            let tenant = input["tenant_id"]
                .as_i64()
                .unwrap_or_else(|| scope.tenant());
            let (account, _) = match client.transaction() {
                Some(tx) => account(tx, scope, tenant, user).await?,
                None => {
                    let pooled = client.sql_client().await?;
                    account(pooled, scope, tenant, user).await?
                }
            };
            Ok(json!({"tenant_id":tenant,"user_id":user,"account":account.name,"signs_out_everywhere":true,"emails_account":true}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let user = input["user_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or(Error::Invalid)?;
            let tenant = input["tenant_id"]
                .as_i64()
                .unwrap_or_else(|| scope.tenant());
            Ok(reset_in(users()?, tx, scope, tenant, user).await?.into())
        })
    }
}
fn schema() -> Value {
    json!({"type":"object","required":["user_id"],"properties":{"tenant_id":{"type":"integer","minimum":1},"user_id":{"type":"integer","minimum":1}}})
}
fn output() -> Value {
    json!({"type":"object"})
}
inventory::submit! {Contribution::new(DEFINITIONS,"core/user.two-factor-recovery",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{operations:&[
    Operation{key:RESET,title:"Reset another person's 2FA",summary:"Turn off an eligible account's 2FA, sign it out everywhere, email the person and close its open reset request.",keywords:&["2fa","two-factor","reset","lost phone", "new phone for 2FA codes"],capability:CAPABILITY,input:schema,output,handler:Handler::SafeWrite(&Reset),channels:Channels::Every,step_up:&[RESET]},
],guides:&[]})}
