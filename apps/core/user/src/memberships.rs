//! Tenant membership invitations for issue 147, keeping the invited account tenant-owned and the
//! accepted sign-in installation-wide.
use crate::{
    accounts::{field_error, validate_email, validate_name, FieldError},
    contributions::INVITE,
    password::{self, check_policy},
    tenant_owner::DEDICATED_OWNER_SIGN_IN,
    UserService,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::Db;
use bilibi_database::{Change, Context, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_security::Scope;
use bilibi_settings::Target;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::SystemTime;

pub const INVITATION_DAYS_KEY: &str = "user.invitation_days";

#[derive(Clone, Debug, Default)]
pub struct InvitationInput {
    pub name: String,
    pub email: String,
    /// Authorization roles to preassign to the pending tenant account.
    pub roles: Vec<i64>,
    /// The operating company desk(s) the new member starts with on acceptance.
    /// Empty stores the sole or current eligible operating company.
    pub companies: Vec<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invitation {
    pub id: i64,
    pub user: i64,
    pub email: String,
}

/// Details for the holder of a valid invitation link. The host counts password attempts by ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvitationAcceptance {
    pub id: i64,
    pub email: String,
    pub inviter_name: Option<String>,
    pub tenant_name: String,
    pub existing_sign_in: bool,
}

pub(crate) fn validate_invitation_input(input: &InvitationInput) -> Vec<FieldError> {
    let mut errors = Vec::new();
    errors.extend(validate_name(&input.name));
    errors.extend(validate_email(&input.email).err());
    errors
}

#[derive(Debug, thiserror::Error)]
pub enum InvitationError {
    #[error("Invalid invitation fields")]
    Validation(Vec<FieldError>),
    #[error("This invitation is invalid or has expired")]
    Link,
    #[error("{DEDICATED_OWNER_SIGN_IN}")]
    DedicatedSignIn,
    #[error(transparent)]
    Access(#[from] Error),
}

impl From<tokio_postgres::Error> for InvitationError {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}

/// Why the operator console refuses to invite the operator's own sign-in into
/// another tenant (ADR 36): entering a tenant's business data is that
/// tenant's decision, made by one of its own administrators.
const OPERATOR_OWN_SIGN_IN: &str =
    "is your own sign-in. Ask one of this tenant's administrators to invite you";
/// Why `invite_member` refuses an impersonated session: inviting someone is
/// account administration, which is never done while viewing as someone else.
const IMPERSONATING_INVITE: &str = "Invitations cannot be sent while viewing as someone else.";

/// One invitation not yet accepted or revoked; an expired one can still be
/// revoked or sent again.
#[derive(Clone, Debug)]
pub struct OpenInvitation {
    pub id: i64,
    pub user: i64,
    pub name: String,
    pub email: String,
    pub sent_at: String,
    pub expires_at: String,
    pub expired: bool,
    /// The primary company the invitation seats them at, when one was chosen.
    pub company: Option<i64>,
    /// All companies the invitation seats them at on acceptance.
    pub companies: Vec<i64>,
    /// Whether the invitation's email was accepted by the mail transport.
    pub delivery: InvitationDelivery,
    /// When the transport accepted or refused it.
    pub delivery_at: Option<String>,
}

/// The mail transport's answer for one invitation email, kept on the
/// invitation so a page never claims a send that has not happened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvitationDelivery {
    /// Queued or being sent; no answer yet (also a row from before this
    /// record, whose old send could not be confirmed).
    Pending,
    /// The transport accepted the message.
    Sent,
    /// The transport refused it; the link was never delivered.
    Failed,
}
impl InvitationDelivery {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "sent" => Self::Sent,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sent => "sent",
            Self::Failed => "failed",
        }
    }
}

use crate::invitation_company::{open_invitation, OPEN_INVITATION};

/// The operator console never invites the operator's own sign-in into
/// another tenant (ADR 36).
fn operator_own_sign_in(scope: &Scope, email: &str) -> std::result::Result<(), InvitationError> {
    if scope
        .setup_operator()
        .is_some_and(|operator| operator.email.eq_ignore_ascii_case(email))
    {
        return Err(InvitationError::Validation(vec![field_error(
            "email",
            OPERATOR_OWN_SIGN_IN,
        )]));
    }
    Ok(())
}

/// Why an impersonating session cannot send or send again an invitation:
/// inviting is account administration, never done while viewing as someone else.
pub(crate) fn refuse_impersonating_invite(
    scope: &Scope,
) -> std::result::Result<(), InvitationError> {
    if scope.impersonator().is_some() {
        return Err(InvitationError::Access(Error::Refused(
            IMPERSONATING_INVITE.into(),
        )));
    }
    Ok(())
}

/// The checks an invitation passes before any read; returns the normalised address.
fn invitation_shape(
    scope: &Scope,
    input: &InvitationInput,
) -> std::result::Result<String, InvitationError> {
    refuse_impersonating_invite(scope)?;
    let mut errors = Vec::new();
    errors.extend(validate_name(&input.name));
    let email = match validate_email(&input.email) {
        Ok(email) => Some(email),
        Err(error) => {
            errors.push(error);
            None
        }
    };
    let Some(email) = email.filter(|_| errors.is_empty()) else {
        return Err(InvitationError::Validation(errors));
    };
    if input.roles.len() > 100
        || input.roles.iter().any(|role| *role <= 0)
        || input
            .roles
            .iter()
            .enumerate()
            .any(|(at, role)| input.roles[..at].contains(role))
    {
        return Err(InvitationError::Access(Error::Invalid));
    }
    Ok(email)
}

pub(crate) fn digest(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

pub(crate) fn token() -> Result<String> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Internal)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn token_shaped(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Records the mail transport's answer on invitation `id`, once. It runs on
/// its own unit of work after the send, as the send does.
pub(crate) async fn record_invitation_delivery(
    db: &mut Db,
    mutations: &MutationBoundary,
    tenant: i64,
    id: i64,
    delivery: InvitationDelivery,
) -> Result<()> {
    let client = db.get_mut().await?;
    let mut tx = mutations
        .begin(
            client,
            Context::system(
                tenant,
                crate::sign_in::PRINCIPAL,
                "user.invitation.delivery",
            ),
        )
        .await?;
    let recorded = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .query(
                        "UPDATE user_invitations SET delivery=$3,delivery_at=now() WHERE tenant_id=$1 AND id=$2 AND accepted_at IS NULL AND revoked_at IS NULL AND delivery IS DISTINCT FROM $3 RETURNING id",
                        &[&tenant, &id, &delivery.as_str()],
                    )
                    .await?;
                let changes = rows
                    .iter()
                    .map(|row| Change {
                        kind: "user.invitation".into(),
                        id: row.get(0),
                        old: json!({"delivery": "pending"}),
                        new: json!({"delivery": delivery.as_str()}),
                    })
                    .collect::<Vec<_>>();
                Ok((!changes.is_empty(), changes))
            })
        })
        .await?;
    if recorded {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(())
}

async fn renewable_invitation(
    client: &tokio_postgres::Client,
    hash: &[u8],
) -> Result<Option<tokio_postgres::Row>> {
    Ok(client.query_opt(
        "SELECT v.tenant_id,v.created_at,v.expires_at,v.delivery,v.delivery_at FROM user_invitations v JOIN users u ON u.tenant_id=v.tenant_id AND u.id=v.user_id JOIN tenants t ON t.id=v.tenant_id WHERE v.token_hash=$1 AND v.accepted_at IS NULL AND v.revoked_at IS NULL AND v.expires_at<=clock_timestamp() AND u.status='invited' AND u.identity_id IS NULL AND u.deleted_at IS NULL AND t.status='active' AND t.deleted_at IS NULL",
        &[&hash],
    ).await?)
}

async fn record_acceptance_refusal(
    client: &tokio_postgres::Client,
    scope: &Scope,
    reason: &str,
) -> Result<()> {
    record_action(
        client,
        &Attribution::from_scope(scope),
        None,
        "user.invitation.accept.refused",
        json!({"result": "refused", "reason": reason}),
        false,
    )
    .await?;
    Ok(())
}

impl UserService {
    /// Sends one invitation email after the write commits, then records
    /// whether the transport accepted it, so a page never reports a send that
    /// has not happened. `tx` must be the transaction that wrote the
    /// invitation.
    pub(crate) fn send_invitation_mail(
        &self,
        tx: &mut MutationTransaction<'_>,
        tenant: i64,
        id: i64,
        message: bilibi_mail::Message,
        link: Option<String>,
    ) {
        let (mailer, background, mutations) = (
            self.mailer.clone(),
            self.background.clone(),
            self.mutations.clone(),
        );
        tx.after_commit(move || {
            background.spawn("an invitation email", move |mut unit| async move {
                let db = &mut unit;
                let delivery = match mailer
                    .deliver_linked_for(db, tenant, &message, link.as_deref())
                    .await
                {
                    Ok(_) => InvitationDelivery::Sent,
                    Err(error) => {
                        bilibi_module_registry::server_log!(
                            Warning,
                            "mail: invitation {id} was not delivered: {error}"
                        );
                        InvitationDelivery::Failed
                    }
                };
                if let Err(error) =
                    record_invitation_delivery(db, &mutations, tenant, id, delivery).await
                {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "mail: invitation {id} delivery could not be recorded: {error}"
                    );
                }
            });
        });
    }
    /// Reads an open invitation for its emailed acceptance page. Invalid,
    /// expired, used and revoked links have the same answer.
    pub async fn member_invitation(
        &self,
        db: &Db,
        raw_token: &str,
    ) -> std::result::Result<InvitationAcceptance, InvitationError> {
        if !token_shaped(raw_token) {
            return Err(InvitationError::Link);
        }
        let client = db.get().await.map_err(Error::from)?;
        let row = client
            .query_opt(
                "SELECT t.name,b.invitation_id IS NOT NULL,EXISTS(SELECT 1 FROM user_identities d
                     WHERE lower(d.email)=v.email AND d.kind='staff' AND d.deleted_at IS NULL
                       AND (b.invitation_id IS NOT NULL OR (d.status='active' AND d.orphaned_at IS NULL))),
                     v.email,inviter.name,v.id
                 FROM user_invitations v
                 LEFT JOIN users inviter ON inviter.tenant_id=v.tenant_id AND inviter.id=v.invited_by
                     AND inviter.deleted_at IS NULL
                 JOIN users u ON u.tenant_id=v.tenant_id AND u.id=v.user_id
                 JOIN tenants t ON t.id=v.tenant_id AND t.status='active' AND t.deleted_at IS NULL
                 LEFT JOIN user_tenant_owner_bootstraps b
                     ON b.tenant_id=v.tenant_id AND b.user_id=v.user_id AND b.invitation_id=v.id
                 WHERE v.token_hash=$1 AND v.accepted_at IS NULL AND v.revoked_at IS NULL
                   AND v.expires_at>clock_timestamp() AND u.status='invited'
                   AND u.identity_id IS NULL AND u.deleted_at IS NULL",
                &[&digest(raw_token)],
            )
            .await?
            .ok_or(InvitationError::Link)?;
        let existing_sign_in = row.get(2);
        if row.get::<_, bool>(1) && existing_sign_in {
            return Err(InvitationError::DedicatedSignIn);
        }
        Ok(InvitationAcceptance {
            id: row.get(5),
            email: row.get(3),
            inviter_name: row.get(4),
            tenant_name: row.get(0),
            existing_sign_in,
        })
    }

    /// Whether the bearer can request a new link for this expired invitation.
    pub async fn member_invitation_can_be_renewed(&self, db: &Db, raw_token: &str) -> Result<bool> {
        if !token_shaped(raw_token) {
            return Ok(false);
        }
        let client = db.get().await?;
        Ok(renewable_invitation(client, &digest(raw_token))
            .await?
            .is_some())
    }

    /// Reissues an expired, still-pending invitation identified by its bearer token.
    /// All other tokens have the same successful response and send no mail.
    pub async fn resend_member_invitation(&self, db: &mut Db, raw_token: &str) -> Result<()> {
        if !token_shaped(raw_token) {
            return Ok(());
        }
        let old_hash = digest(raw_token);
        let client = db.get_mut().await?;
        let Some(row) = renewable_invitation(client, &old_hash).await? else {
            return Ok(());
        };
        let tenant: i64 = row.get(0);
        let old_created_at: SystemTime = row.get(1);
        let old_expires_at: SystemTime = row.get(2);
        let old_delivery: Option<String> = row.get(3);
        let old_delivery_at: Option<SystemTime> = row.get(4);
        let new_token = token()?;
        let new_hash = digest(&new_token);
        let rollback_old_hash = old_hash.clone();
        let rollback_new_hash = new_hash.clone();
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, crate::sign_in::PRINCIPAL, "user.invitation.reissue"),
            )
            .await?;
        let issued = tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_opt(
                "UPDATE user_invitations v SET token_hash=$3, expires_at=clock_timestamp()+LEAST(GREATEST(v.expires_at-v.created_at, interval '1 day'), interval '60 days'), created_at=clock_timestamp(), delivery='pending', delivery_at=NULL FROM users u, tenants t WHERE v.tenant_id=$1 AND v.token_hash=$2 AND v.accepted_at IS NULL AND v.revoked_at IS NULL AND v.expires_at<=clock_timestamp() AND u.tenant_id=v.tenant_id AND u.id=v.user_id AND u.status='invited' AND u.identity_id IS NULL AND u.deleted_at IS NULL AND t.id=v.tenant_id AND t.status='active' AND t.deleted_at IS NULL RETURNING v.id,v.email,u.name,t.name",
                &[&tenant, &old_hash, &new_hash],
            ).await?;
            let Some(row) = row else { return Err(Error::Conflict) };
            let id: i64 = row.get(0);
            let details = (id, row.get::<_, String>(1), row.get::<_, String>(2), row.get::<_, String>(3));
            Ok((details, vec![Change { kind: "user.invitation".into(), id, old: json!({"status": "pending"}), new: json!({"status": "pending", "reissued": true}) }]))
        })).await;
        let (id, email, name, tenant_name) = match issued {
            Ok(details) => details,
            Err(Error::Conflict) => {
                tx.rollback().await?;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let (message, link) =
            self.invitation_mail((&name, &email), &tenant_name, None, &new_token)?;
        let mailer = self.mailer.clone();
        let background = self.background.clone();
        let mutations = self.mutations.clone();
        tx.after_commit(move || {
            background.spawn("a user invitation email", move |mut unit| async move {
                let db = &mut unit;
                let delivered = mailer.deliver_linked_for(db, tenant, &message, Some(&link)).await;
                if let Err(error) = delivered {
                    bilibi_module_registry::server_log!(Warning,"mail: user invitation {id} was not delivered: {error}");
                    let restore = async {
                        let client = db.get_mut().await?;
                        let mut tx = mutations.begin(client, Context::system(tenant, crate::sign_in::PRINCIPAL, "user.invitation.reissue_withdrawn")).await?;
                        let restored = tx.mutate(move |sql| Box::pin(async move {
                            let row = sql.query_opt("UPDATE user_invitations SET token_hash=$3,expires_at=$5,created_at=$6,delivery=$7,delivery_at=$8 WHERE tenant_id=$1 AND id=$2 AND token_hash=$4 AND accepted_at IS NULL AND revoked_at IS NULL RETURNING id", &[&tenant, &id, &rollback_old_hash, &rollback_new_hash, &old_expires_at, &old_created_at, &old_delivery, &old_delivery_at]).await?;
                            if row.is_none() { return Err(Error::Conflict); }
                            Ok(((), vec![Change { kind: "user.invitation".into(), id, old: json!({"status": "pending", "reissued": true}), new: json!({"status": "pending", "delivery_failed": true}) }]))
                        })).await;
                        match restored { Ok(()) => tx.commit().await?, Err(Error::Conflict) => tx.rollback().await?, Err(error) => return Err(error) }
                        Ok::<(), Error>(())
                    }.await;
                    match restore {
                        Ok(()) => {}
                        Err(error) => {
                            bilibi_module_registry::server_log!(Warning,"mail: user invitation {id} could not be restored: {error}");
                            if let Err(error) = record_invitation_delivery(db, &mutations, tenant, id, InvitationDelivery::Failed).await {
                                bilibi_module_registry::server_log!(Warning,"mail: user invitation {id} delivery could not be recorded: {error}");
                            }
                        }
                    }
                } else if let Err(error) = record_invitation_delivery(db, &mutations, tenant, id, InvitationDelivery::Sent).await {
                    bilibi_module_registry::server_log!(Warning,"mail: user invitation {id} delivery could not be recorded: {error}");
                }
            });
        });
        tx.commit().await?;
        Ok(())
    }

    /// Sends one open invitation again with a new one-time link for the
    /// configured invitation days, keeping the account, roles and desks it
    /// holds. The earlier link stops working. An expired invitation is only
    /// sent again by someone who may give every role it carries, as Change
    /// roles requires. Inside the caller's audited transaction; the email
    /// goes after it commits and its outcome is recorded on the invitation.
    pub async fn resend_member_invitation_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        invitation: i64,
    ) -> std::result::Result<(), InvitationError> {
        if invitation <= 0 {
            return Err(InvitationError::Link);
        }
        let scope = self.fresh(tx.sql(), scope).await?;
        refuse_impersonating_invite(&scope)?;
        bilibi_authz::authorize_key(tx.sql(), &scope, INVITE).await?;
        let tenant = scope.tenant();
        let days = self
            .settings
            .definitions()
            .lookup(INVITATION_DAYS_KEY)?
            .setting
            .definition()
            .and_then(|definition| (definition.default)().as_i64())
            .and_then(|days| i32::try_from(days).ok())
            .filter(|days| (1..=60).contains(days))
            .ok_or(Error::Internal)
            .map_err(InvitationError::Access)?;
        // Hold the invitation while reading it: the roles and expiry checked
        // here are the ones the update below reissues.
        let row = tx
            .sql()
            .query_opt(
                "SELECT v.user_id,v.email,u.name,t.name,v.expires_at<=clock_timestamp(),
                   EXISTS(SELECT 1 FROM user_tenant_owner_bootstraps b
                     WHERE b.tenant_id=v.tenant_id AND b.user_id=v.user_id AND b.invitation_id=v.id)
                 FROM user_invitations v
                 JOIN users u ON u.tenant_id=v.tenant_id AND u.id=v.user_id
                 JOIN tenants t ON t.id=v.tenant_id AND t.status='active' AND t.deleted_at IS NULL
                 WHERE v.tenant_id=$1 AND v.id=$2 AND v.accepted_at IS NULL AND v.revoked_at IS NULL
                   AND u.status='invited' AND u.deleted_at IS NULL
                 FOR UPDATE OF v,u",
                &[&tenant, &invitation],
            )
            .await?
            .ok_or(InvitationError::Link)?;
        let user: i64 = row.get(0);
        let expired: bool = row.get(4);
        if expired {
            // A new link revives an expired invitation, so it needs the same
            // authority as changing its roles.
            let carried: Vec<i64> = bilibi_authz::roles::assignments(tx.sql(), &scope, user)
                .await?
                .into_iter()
                .map(|assignment| assignment.role.id)
                .collect();
            let grantable: Vec<i64> = self
                .grantable_roles(tx.sql(), &scope)
                .await?
                .into_iter()
                .map(|role| role.id)
                .collect();
            if carried.iter().any(|role| !grantable.contains(role)) {
                return Err(InvitationError::Access(Error::Refused(
                    "This invitation gives roles you cannot give. Ask someone who can, or revoke it and invite again."
                        .into(),
                )));
            }
        }
        let raw_token = token().map_err(InvitationError::Access)?;
        let token_hash = digest(&raw_token);
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.query_one(
                    "UPDATE user_invitations SET token_hash=$3, created_at=clock_timestamp(), expires_at=clock_timestamp()+make_interval(days=>$4::int), delivery='pending', delivery_at=NULL WHERE tenant_id=$1 AND id=$2 RETURNING id",
                    &[&tenant, &invitation, &token_hash, &days],
                )
                .await?;
                let changes = vec![Change {
                    kind: "user.invitation".into(),
                    id: invitation,
                    old: json!({"status": "pending"}),
                    new: json!({"status": "pending", "reissued": true, "delivery": "pending"}),
                }];
                Ok(((), changes))
            })
        })
        .await?;
        let email: String = row.get(1);
        let name: String = row.get(2);
        let tenant_name: String = row.get(3);
        let owner: bool = row.get(5);
        if owner {
            let (message, link) = crate::tenant_owner::owner_message(
                &name,
                &email,
                &tenant_name,
                &self.origin,
                &raw_token,
                days,
            )
            .map_err(|_| InvitationError::Access(Error::Invalid))?;
            self.send_invitation_mail(tx, tenant, invitation, message, Some(link));
        } else {
            let (message, link) =
                self.invitation_mail((&name, &email), &tenant_name, None, &raw_token)?;
            self.send_invitation_mail(tx, tenant, invitation, message, Some(link));
        }
        Ok(())
    }

    /// Prepares one tenant-owned account and emails a one-time invitation.
    /// The response never reveals whether the address already has a sign-in.
    pub async fn invite_member(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: &InvitationInput,
    ) -> std::result::Result<Invitation, InvitationError> {
        invitation_shape(scope, input)?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.invitation.create"),
            )
            .await?;
        let invitation = self.invite_member_in(&mut tx, scope, input).await?;
        tx.commit().await?;
        Ok(invitation)
    }

    /// What [`UserService::invite_member`] would refuse, read without
    /// writing: the fields, the invite capability, an address already in the
    /// workspace and a preassigned role the inviter may not give. An agent's
    /// review shows it; the write checks all of it again. `Ok(true)` when it
    /// replaces an open invitation to the same address.
    pub async fn check_member_invitation(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        input: &InvitationInput,
    ) -> std::result::Result<bool, InvitationError> {
        let email = invitation_shape(scope, input)?;
        let scope = self.fresh(client, scope).await?;
        bilibi_authz::authorize_key(client, &scope, INVITE).await?;
        operator_own_sign_in(&scope, &email)?;
        if crate::sign_in_identity::in_tenant(client, scope.tenant(), &email).await? {
            return Err(InvitationError::Validation(vec![field_error(
                "email",
                "already belongs to this workspace",
            )]));
        }
        let offered = self.grantable_roles(client, &scope).await?;
        if let Some(role) = input
            .roles
            .iter()
            .find(|role| !offered.iter().any(|offered| offered.id == **role))
        {
            return Err(InvitationError::Validation(vec![field_error(
                "roles",
                format!("include role {role}, which you cannot give"),
            )]));
        }
        crate::invitation_company::resolve_companies(client, &scope, &input.companies).await?;
        Ok(client
            .query_opt(
                "SELECT 1 FROM user_invitations WHERE tenant_id=$1 AND email=$2 AND accepted_at IS NULL AND revoked_at IS NULL",
                &[&scope.tenant(), &email],
            )
            .await?
            .is_some())
    }

    /// The roles an inviter may preassign: those of the companies they see
    /// whose every grant they hold at least as far (a full-access role only
    /// for a full-access inviter). Nothing without role assignment. The
    /// platform operator on this tenant's setup (ADR 36) holds no grant here
    /// to compare and may give any staff role: full access, or one whose
    /// every capability is a staff one.
    pub async fn grantable_roles(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<bilibi_authz::roles::RoleSummary>> {
        match bilibi_authz::authorize_key(client, scope, bilibi_authz::roles::UPDATE).await {
            Ok(()) => {}
            Err(Error::Forbidden) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
        let companies = self.sso_grants.visible_companies(client, scope).await?;
        let roles = bilibi_authz::roles::list(
            client,
            scope,
            &companies,
            &bilibi_authz::roles::Query {
                search: String::new(),
                sort: bilibi_authz::roles::Sort::Name,
                descending: false,
                page: 1,
                page_size: bilibi_authz::roles::MAX_PAGE_SIZE,
            },
        )
        .await?
        .entries;
        let grantable = bilibi_authz::roles::grantable(
            client,
            scope,
            &roles.iter().map(|role| role.id).collect::<Vec<_>>(),
        )
        .await?;
        Ok(roles
            .into_iter()
            .filter(|role| grantable.contains(&role.id))
            .collect())
    }

    /// [`UserService::invite_member`] inside the caller's audited transaction
    /// (an agent plan's commit, which may carry several invitations): the same
    /// checks, role grants with their step-up, and the email once the caller
    /// commits.
    pub async fn invite_member_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        input: &InvitationInput,
    ) -> std::result::Result<Invitation, InvitationError> {
        let email = invitation_shape(scope, input)?;
        let name = input.name.trim().to_owned();
        let raw_token = token()?;
        let token_hash = digest(&raw_token);
        let scope = self.fresh(tx.sql(), scope).await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, INVITE).await?;
        let days = self
            .settings
            .get(tx.sql(), &scope, Target::Tenant, INVITATION_DAYS_KEY)
            .await?
            .value
            .as_i64()
            .unwrap_or(7)
            .clamp(1, 60) as i32;
        let tenant = scope.tenant();
        // The platform operator inviting from the operator console (ADR 36)
        // has no account in this tenant to name; the audit trail names the
        // operator, as it names a deployment's first-owner invitation.
        let inviter = scope.setup_operator().is_none().then(|| scope.user());
        operator_own_sign_in(&scope, &email)?;
        if crate::sign_in_identity::in_tenant(tx.sql(), tenant, &email).await? {
            return Err(InvitationError::Validation(vec![field_error(
                "email",
                "already belongs to this workspace",
            )]));
        }
        let companies =
            crate::invitation_company::resolve_companies(tx.sql(), &scope, &input.companies)
                .await?;
        let primary_company: Option<i64> = companies.first().copied();
        let store_companies = companies.clone();
        let tenant_name: String = tx
            .sql()
            .query_one(
                "SELECT name FROM tenants WHERE id=$1 AND status='active' AND deleted_at IS NULL FOR SHARE",
                &[&tenant],
            )
            .await?
            .get(0);
        let (insert_name, insert_email) = (name.clone(), email.clone());
        let invitation = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let mut changes = Vec::new();
                    for row in sql
                        .query(
                            "UPDATE user_invitations SET revoked_at=now() WHERE tenant_id=$1 AND email=$2 AND accepted_at IS NULL AND revoked_at IS NULL RETURNING id,user_id",
                            &[&tenant, &insert_email],
                        )
                        .await?
                    {
                        let invitation_id: i64 = row.get(0);
                        let old_user: i64 = row.get(1);
                        sql.execute(
                            "UPDATE users SET status='deleted',deleted_at=now(),version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND status='invited' AND identity_id IS NULL",
                            &[&tenant, &old_user],
                        )
                        .await?;
                        changes.push(Change {
                            kind: "user.invitation".into(),
                            id: invitation_id,
                            old: json!({"status": "pending"}),
                            new: json!({"status": "revoked", "reason": "replaced"}),
                        });
                        changes.push(Change {
                            kind: "user".into(),
                            id: old_user,
                            old: json!({"status": "invited"}),
                            new: json!({"status": "deleted", "reason": "invitation_replaced"}),
                        });
                    }
                    let user: i64 = sql
                        .query_one(
                            "INSERT INTO users(tenant_id,name,status) VALUES($1,$2,'invited') RETURNING id",
                            &[&tenant, &insert_name],
                        )
                        .await?
                        .get(0);
                    let id: i64 = sql
                        .query_one(
                            "INSERT INTO user_invitations(tenant_id,user_id,email,token_hash,invited_by,expires_at,company_id,delivery) VALUES($1,$2,$3,$4,$5,now()+make_interval(days=>$6::int),$7,'pending') RETURNING id",
                            &[&tenant, &user, &insert_email, &token_hash, &inviter, &days, &primary_company],
                        )
                        .await?
                        .get(0);
                    crate::invitation_company::store_companies_in(sql, tenant, id, &store_companies)
                        .await?;
                    changes.push(Change {
                        kind: "user".into(),
                        id: user,
                        old: json!(null),
                        new: json!({"name": insert_name, "status": "invited"}),
                    });
                    changes.push(Change {
                        kind: "user.invitation".into(),
                        id,
                        old: json!(null),
                        new: json!({"user_id": user, "email": insert_email, "status": "pending", "company_id": primary_company, "company_ids": store_companies}),
                    });
                    Ok((Invitation { id, user, email: insert_email }, changes))
                })
            })
            .await?;
        for role in &input.roles {
            self.sso_grants
                .assign_role_with_in(
                    tx,
                    &scope,
                    invitation.user,
                    *role,
                    true,
                    &bilibi_authz::grants::Assignment::default(),
                )
                .await?;
        }
        let tenant = scope.tenant();
        let (message, link) =
            self.invitation_mail((&name, &email), &tenant_name, Some(days), &raw_token)?;
        self.send_invitation_mail(tx, tenant, invitation.id, message, Some(link));
        Ok(invitation)
    }

    /// The name, email and preassigned roles of `user`'s open invitation,
    /// with each role's name, so Invite User can send it again with other
    /// roles: [`Self::invite_member`] with the same email replaces the open
    /// invitation. `None` once the person accepted or the invitation was
    /// revoked.
    pub async fn pending_member_invitation(
        &self,
        db: &Db,
        scope: &Scope,
        user: i64,
    ) -> Result<Option<(InvitationInput, Vec<(i64, String)>)>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope).await?;
        bilibi_authz::authorize_key(&**client, &scope, INVITE).await?;
        let Some(row) = client
            .query_opt(
                "SELECT inv.id,u.name,inv.email,inv.company_id FROM users u JOIN user_invitations inv ON inv.tenant_id=u.tenant_id AND inv.user_id=u.id WHERE u.tenant_id=$1 AND u.id=$2 AND u.kind='staff' AND u.status='invited' AND u.deleted_at IS NULL AND inv.accepted_at IS NULL AND inv.revoked_at IS NULL ORDER BY inv.id DESC LIMIT 1",
                &[&scope.tenant(), &user],
            )
            .await?
        else {
            return Ok(None);
        };
        let mut named: Vec<(i64, String)> =
            bilibi_authz::roles::assignments(&**client, &scope, user)
                .await?
                .into_iter()
                .map(|assignment| (assignment.role.id, assignment.role.name))
                .collect();
        named.sort_unstable();
        named.dedup();
        let roles = named.iter().map(|(id, _)| *id).collect();
        let companies = crate::invitation_company::load_companies(
            &**client,
            scope.tenant(),
            row.get(0),
            row.get(3),
        )
        .await?;
        Ok(Some((
            InvitationInput {
                name: row.get(1),
                email: row.get(2),
                roles,
                companies,
            },
            named,
        )))
    }

    /// Revokes one open invitation and removes its still-pending tenant
    /// account. Accepted, already-revoked and unknown invitations are the
    /// same not-found answer.
    pub async fn revoke_member_invitation(
        &self,
        db: &mut Db,
        scope: &Scope,
        invitation: i64,
    ) -> std::result::Result<(), InvitationError> {
        if invitation <= 0 {
            return Err(InvitationError::Link);
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                scope.mutation_context("user.invitation.revoke"),
            )
            .await?;
        self.revoke_member_invitation_in(&mut tx, scope, invitation)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// [`UserService::revoke_member_invitation`] inside the caller's audited
    /// transaction (an agent plan's commit); the caller commits.
    pub async fn revoke_member_invitation_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        invitation: i64,
    ) -> std::result::Result<(), InvitationError> {
        if invitation <= 0 {
            return Err(InvitationError::Link);
        }
        let scope = self.fresh(tx.sql(), scope).await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, INVITE).await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_opt(
                        "UPDATE user_invitations SET revoked_at=now() WHERE tenant_id=$1 AND id=$2 AND accepted_at IS NULL AND revoked_at IS NULL RETURNING user_id",
                        &[&tenant, &invitation],
                    )
                    .await?
                    .ok_or(Error::NotFound)?;
                let user: i64 = row.get(0);
                let changed = sql
                    .execute(
                        "UPDATE users SET status='deleted',deleted_at=now(),version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND status='invited' AND identity_id IS NULL AND deleted_at IS NULL",
                        &[&tenant, &user],
                    )
                    .await?;
                if changed != 1 {
                    return Err(Error::NotFound);
                }
                Ok((
                    (),
                    vec![
                        Change {
                            kind: "user.invitation".into(),
                            id: invitation,
                            old: json!({"status": "pending"}),
                            new: json!({"status": "revoked"}),
                        },
                        Change {
                            kind: "user".into(),
                            id: user,
                            old: json!({"status": "invited"}),
                            new: json!({"status": "deleted", "reason": "invitation_revoked"}),
                        },
                    ],
                ))
            })
        })
        .await
        .map_err(|error| match error {
            Error::NotFound => InvitationError::Link,
            other => InvitationError::Access(other),
        })?;
        Ok(())
    }

    /// The workspace's open invitations, newest first, for an agent to find
    /// the one to revoke. Needs the user list capability, as the Users page
    /// that marks them does.
    pub async fn open_member_invitations(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<OpenInvitation>> {
        bilibi_authz::authorize_key(client, scope, crate::contributions::LIST).await?;
        client
            .query(
                &format!("{OPEN_INVITATION} ORDER BY v.created_at DESC,v.id DESC LIMIT 500"),
                &[&scope.tenant()],
            )
            .await?
            .iter()
            .map(open_invitation)
            .collect()
    }

    /// One open invitation of the workspace by its ID, for the review of its
    /// revoke. Needs the invite capability, as the revoke does: an inviter may
    /// read back the name and address of an invitation they could withdraw.
    pub(crate) async fn open_member_invitation(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        invitation: i64,
    ) -> Result<Option<OpenInvitation>> {
        let scope = self.fresh(client, scope).await?;
        bilibi_authz::authorize_key(client, &scope, INVITE).await?;
        client
            .query_opt(
                &format!("{OPEN_INVITATION} AND v.id=$2"),
                &[&scope.tenant(), &invitation],
            )
            .await?
            .as_ref()
            .map(open_invitation)
            .transpose()
    }

    /// Accepts an invitation with the already authenticated platform sign-in.
    /// The address must match, but the target tenant never learns the other
    /// membership through the result or its audit payload.
    pub async fn accept_member_invitation(
        &self,
        db: &mut Db,
        signed_in: &Scope,
        raw_token: &str,
    ) -> std::result::Result<i64, InvitationError> {
        if signed_in.impersonator().is_some() {
            let client = db.get().await.map_err(Error::from)?;
            record_acceptance_refusal(client, signed_in, "impersonating").await?;
            return Err(Error::Forbidden.into());
        }
        if !token_shaped(raw_token) {
            return Err(InvitationError::Link);
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        self.accept_with_identity(client, raw_token, signed_in)
            .await
    }

    /// Accepts an invitation for a new address and creates its home sign-in.
    /// Returns the user.
    pub async fn accept_new_member_invitation(
        &self,
        db: &mut Db,
        raw_token: &str,
        password: &str,
    ) -> std::result::Result<i64, InvitationError> {
        Ok(self
            .accept_new_member_invitation_with_return(db, raw_token, password)
            .await?
            .0)
    }

    /// Same acceptance as [`Self::accept_new_member_invitation`], also returning
    /// the invited address so the host can sign the new member in.
    pub async fn accept_new_member_invitation_with_return(
        &self,
        db: &mut Db,
        raw_token: &str,
        password: &str,
    ) -> std::result::Result<(i64, String), InvitationError> {
        self.accept_new_member_invitation_named_with_return(db, raw_token, password, None)
            .await
    }

    /// Validates an optional member name supplied on the invitation form before
    /// the host spends a join-attempt slot.
    pub fn validate_invitation_name(
        &self,
        chosen_name: Option<&str>,
    ) -> std::result::Result<Option<String>, Vec<String>> {
        match chosen_name.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => bilibi_person::validate_person(&bilibi_person::PersonInput {
                name: name.to_owned(),
                kind: bilibi_person::PersonKind::Human,
                email: None,
                phone: None,
            })
            .map(|person| Some(person.name))
            .map_err(|errors| {
                errors
                    .into_iter()
                    .map(|error| error.message.to_owned())
                    .collect()
            }),
            None => Ok(None),
        }
    }

    /// Same acceptance as [`Self::accept_new_member_invitation_with_return`],
    /// optionally updating the member's display name when they supply one.
    pub async fn accept_new_member_invitation_named_with_return(
        &self,
        db: &mut Db,
        raw_token: &str,
        password: &str,
        chosen_name: Option<&str>,
    ) -> std::result::Result<(i64, String), InvitationError> {
        if !token_shaped(raw_token) {
            return Err(InvitationError::Link);
        }
        let chosen_name = self
            .validate_invitation_name(chosen_name)
            .map_err(|errors| {
                InvitationError::Validation(
                    errors
                        .into_iter()
                        .map(|message| field_error("name", message))
                        .collect(),
                )
            })?;
        if let Err(error) = check_policy(password) {
            return Err(InvitationError::Validation(vec![field_error(
                "password",
                error.to_string(),
            )]));
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        let row = client
            .query_opt(
                "SELECT i.tenant_id,i.user_id,i.email,b.invitation_id IS NOT NULL
                 FROM user_invitations i
                 JOIN users u ON u.tenant_id=i.tenant_id AND u.id=i.user_id
                 LEFT JOIN user_tenant_owner_bootstraps b
                     ON b.tenant_id=i.tenant_id AND b.user_id=i.user_id AND b.invitation_id=i.id
                 WHERE i.token_hash=$1 AND i.accepted_at IS NULL AND i.revoked_at IS NULL
                   AND i.expires_at>clock_timestamp() AND u.status='invited'
                   AND u.identity_id IS NULL AND u.deleted_at IS NULL",
                &[&digest(raw_token)],
            )
            .await?
            .ok_or(InvitationError::Link)?;
        let (tenant, user, email): (i64, i64, String) = (row.get(0), row.get(1), row.get(2));
        let owner: bool = row.get(3);
        let existing: Option<i64> = client
            .query_opt(
                "SELECT id FROM user_identities WHERE kind='staff' AND deleted_at IS NULL AND lower(email)=$1",
                &[&email],
            )
            .await?
            .map(|row| row.get(0));
        if owner && existing.is_some() {
            return Err(InvitationError::DedicatedSignIn);
        }
        let hash = password::hash(password).await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                crate::invitation_company::accept_context(tenant, user, owner),
            )
            .await?;
        self.lock_tenant_owner_in(&tx, tenant, user).await?;
        if crate::sign_in_identity::in_tenant(tx.sql(), tenant, &email).await? {
            tx.rollback().await?;
            return Err(if owner {
                InvitationError::DedicatedSignIn
            } else {
                InvitationError::Link
            });
        }
        let invitation = match match existing {
            Some(identity) => {
                finish_orphan_acceptance(
                    &mut tx,
                    raw_token,
                    tenant,
                    user,
                    identity,
                    hash,
                    chosen_name,
                )
                .await
            }
            None => {
                finish_new_acceptance(
                    &mut tx,
                    raw_token,
                    tenant,
                    user,
                    email.clone(),
                    hash,
                    chosen_name,
                )
                .await
            }
        } {
            Ok(invitation) => invitation,
            Err(error) => {
                let refusal = match error {
                    Error::Conflict if owner => Err(InvitationError::DedicatedSignIn),
                    Error::NotFound | Error::Conflict => Err(InvitationError::Link),
                    other => Err(other.into()),
                };
                tx.rollback().await?;
                return refusal;
            }
        };
        self.settle_tenant_owner_in(&mut tx, tenant, user, invitation)
            .await?;
        if !owner {
            crate::invitation_company::seat(self, &mut tx, tenant, user, &digest(raw_token))
                .await?;
        }
        tx.commit().await?;
        Ok((user, email))
    }

    async fn accept_with_identity(
        &self,
        client: &mut tokio_postgres::Client,
        raw_token: &str,
        signed_in: &Scope,
    ) -> std::result::Result<i64, InvitationError> {
        let row = client
            .query_opt(
                "SELECT v.tenant_id,v.user_id,v.email FROM user_invitations v JOIN users u ON u.tenant_id=v.tenant_id AND u.id=v.user_id WHERE v.token_hash=$1 AND v.accepted_at IS NULL AND v.revoked_at IS NULL AND v.expires_at>clock_timestamp() AND u.status='invited' AND u.identity_id IS NULL AND u.deleted_at IS NULL",
                &[&digest(raw_token)],
            )
            .await?
            .ok_or(InvitationError::Link)?;
        let (tenant, user): (i64, i64) = (row.get(0), row.get(1));
        let mut tx = self
            .mutations
            .begin(
                client,
                crate::invitation_company::accept_context(tenant, user, false),
            )
            .await?;
        let identity = match self.hold_invitation_sign_in(tx.sql(), signed_in).await {
            Ok(identity) => identity,
            Err(error @ (Error::Unauthorized | Error::Forbidden | Error::NotFound)) => {
                tx.rollback().await?;
                record_acceptance_refusal(client, signed_in, "source_session_unavailable").await?;
                return Err(error.into());
            }
            Err(error) => return Err(error.into()),
        };
        if tx
            .sql()
            .query_opt(
                "SELECT 1 FROM user_tenant_owner_bootstraps b
                 JOIN user_invitations i ON i.tenant_id=b.tenant_id AND i.id=b.invitation_id
                 WHERE b.tenant_id=$1 AND b.user_id=$2 AND i.user_id=b.user_id AND i.token_hash=$3",
                &[&tenant, &user, &digest(raw_token)],
            )
            .await?
            .is_some()
        {
            tx.rollback().await?;
            return Err(InvitationError::DedicatedSignIn);
        }
        if crate::sign_in_identity::in_tenant(tx.sql(), tenant, row.get(2)).await? {
            tx.rollback().await?;
            return Err(InvitationError::Link);
        }
        if let Err(error) = finish_acceptance(&mut tx, raw_token, tenant, user, identity).await {
            let refusal = match error {
                Error::NotFound => Err(InvitationError::Link),
                other => Err(other.into()),
            };
            tx.rollback().await?;
            return refusal;
        }
        crate::invitation_company::seat(self, &mut tx, tenant, user, &digest(raw_token)).await?;
        tx.commit().await?;
        Ok(user)
    }

    async fn hold_invitation_sign_in(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
    ) -> Result<i64> {
        bilibi_person::hold_account_standing(tx, scope).await?;
        let person = scope.actor().person().map(|person| person.get());
        let row = tx
            .query_opt(
                "SELECT i.id FROM tenants t JOIN users u ON u.tenant_id=t.id
             JOIN user_identities i ON i.id=u.identity_id
             WHERE t.id=$1 AND u.id=$2 AND t.status='active' AND t.deleted_at IS NULL
               AND u.kind='staff' AND u.status='active' AND u.deleted_at IS NULL
               AND u.person_id IS NOT DISTINCT FROM $3
               AND i.kind='staff' AND i.status='active' AND i.deleted_at IS NULL
             FOR SHARE OF t,u,i",
                &[&scope.tenant(), &scope.user(), &person],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        self.fresh(tx, scope).await?;
        self.sessions.hold_current(tx, scope).await?;
        Ok(row.get(0))
    }
}

async fn finish_new_acceptance(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    raw_token: &str,
    tenant: i64,
    user: i64,
    email: String,
    hash: String,
    chosen_name: Option<String>,
) -> Result<i64> {
    let token_hash = digest(raw_token);
    tx.mutate(move |sql| {
        Box::pin(async move {
            let invitation: i64 = sql
                .query_opt(
                    "UPDATE user_invitations SET accepted_at=now() WHERE tenant_id=$1 AND user_id=$2 AND token_hash=$3 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at>clock_timestamp() RETURNING id",
                    &[&tenant, &user, &token_hash],
                )
                .await?
                .ok_or(Error::NotFound)?
                .get(0);
            let identity: i64 = sql
                .query_opt(
                    "INSERT INTO user_identities(kind,email,password_hash,email_verified_at,last_tenant_id)
                     VALUES('staff',$1,$2,now(),$3)
                     ON CONFLICT (lower(email)) WHERE deleted_at IS NULL AND kind='staff' DO NOTHING
                     RETURNING id",
                    &[&email, &hash, &tenant],
                )
                .await?
                .ok_or(Error::Conflict)?
                .get(0);
            let changed = sql
                .execute(
                    "UPDATE users SET identity_id=$3,name=COALESCE($4,name),status='active',version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND status='invited' AND identity_id IS NULL AND deleted_at IS NULL",
                    &[&tenant, &user, &identity, &chosen_name],
                )
                .await?;
            if changed != 1 {
                return Err(Error::NotFound);
            }
            let mut user_new = json!({"status": "active", "identity_id": identity});
            if let Some(name) = chosen_name {
                user_new["name"] = json!(name);
            }
            Ok((
                invitation,
                vec![
                    Change {
                        kind: "user_identity".into(),
                        id: identity,
                        old: json!(null),
                        new: json!({
                            "kind": "staff",
                            "email": email,
                            "password_hash": "set",
                        }),
                    },
                    Change {
                        kind: "user".into(),
                        id: user,
                        old: json!({"status": "invited"}),
                        new: user_new,
                    },
                    Change {
                        kind: "user.invitation".into(),
                        id: invitation,
                        old: json!({"status": "pending"}),
                        new: json!({"status": "accepted"}),
                    },
                ],
            ))
        })
    })
    .await
}

async fn finish_acceptance(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    raw_token: &str,
    tenant: i64,
    user: i64,
    identity: i64,
) -> Result<()> {
    let token_hash = digest(raw_token);
    tx.mutate(move |sql| {
        Box::pin(async move {
            let invitation: i64 = sql
                .query_opt(
                    "UPDATE user_invitations v SET accepted_at=now()
                     WHERE v.tenant_id=$1 AND v.user_id=$2 AND v.token_hash=$3
                       AND v.accepted_at IS NULL AND v.revoked_at IS NULL AND v.expires_at>clock_timestamp()
                       AND EXISTS (SELECT 1 FROM user_identities i
                           WHERE i.id=$4 AND lower(i.email)=v.email AND i.kind='staff'
                             AND i.status='active' AND i.deleted_at IS NULL FOR SHARE OF i)
                       AND NOT EXISTS (SELECT 1 FROM users m WHERE m.tenant_id=v.tenant_id
                           AND m.identity_id=$4 AND m.deleted_at IS NULL)
                     RETURNING v.id",
                    &[&tenant, &user, &token_hash, &identity],
                )
                .await?
                .ok_or(Error::NotFound)?
                .get(0);
            let changed = sql
                .execute(
                    "UPDATE users SET identity_id=$3,status='active',version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 AND status='invited' AND identity_id IS NULL AND deleted_at IS NULL",
                    &[&tenant, &user, &identity],
                )
                .await?;
            if changed != 1 {
                return Err(Error::NotFound);
            }
            let lifecycle = crate::identity_lifecycle::clear_orphaned(sql, identity).await?;
            let mut changes = vec![
                Change {
                    kind: "user".into(),
                    id: user,
                    old: json!({"status": "invited"}),
                    new: json!({"status": "active", "identity_id": identity}),
                },
                Change {
                    kind: "user.invitation".into(),
                    id: invitation,
                    old: json!({"status": "pending"}),
                    new: json!({"status": "accepted"}),
                },
            ];
            if let Some(change) = lifecycle {
                changes.push(change);
            }
            Ok((
                (),
                changes,
            ))
        })
    })
    .await
}

async fn finish_orphan_acceptance(
    tx: &mut bilibi_database::MutationTransaction<'_>,
    raw_token: &str,
    tenant: i64,
    user: i64,
    identity: i64,
    hash: String,
    chosen_name: Option<String>,
) -> Result<i64> {
    let token_hash = digest(raw_token);
    tx.mutate(move |sql| {
        Box::pin(async move {
            sql.query_opt(
                "SELECT id FROM user_identities i WHERE i.id=$1 AND i.kind='staff'
                   AND i.status='active' AND i.deleted_at IS NULL AND i.orphaned_at IS NOT NULL
                   AND NOT EXISTS(SELECT 1 FROM users m WHERE m.identity_id=i.id AND m.deleted_at IS NULL)
                 FOR UPDATE",
                &[&identity],
            )
            .await?
            .ok_or(Error::Conflict)?;
            let invitation: i64 = sql
                .query_opt(
                    "UPDATE user_invitations SET accepted_at=now()
                     WHERE tenant_id=$1 AND user_id=$2 AND token_hash=$3 AND accepted_at IS NULL
                       AND revoked_at IS NULL AND expires_at>clock_timestamp() RETURNING id",
                    &[&tenant, &user, &token_hash],
                )
                .await?
                .ok_or(Error::NotFound)?
                .get(0);
            let changed = sql
                .execute(
                    "UPDATE users SET identity_id=$3,name=COALESCE($4,name),status='active',version=version+1,updated_at=now()
                     WHERE tenant_id=$1 AND id=$2 AND status='invited' AND identity_id IS NULL AND deleted_at IS NULL",
                    &[&tenant, &user, &identity, &chosen_name],
                )
                .await?;
            if changed != 1 {
                return Err(Error::NotFound);
            }
            sql.execute(
                "UPDATE user_identities SET password_hash=$2,password_version=password_version+1,email_verified_at=now(),orphaned_at=NULL,last_tenant_id=$3,updated_at=now() WHERE id=$1",
                &[&identity, &hash, &tenant],
            )
            .await?;
            sql.execute(
                "DELETE FROM password_reset_tokens WHERE identity_id=$1",
                &[&identity],
            )
            .await?;
            Ok((
                invitation,
                vec![
                    Change {
                        kind: "user_identity".into(),
                        id: identity,
                        old: json!({"membership_state":"unused"}),
                        new: json!({"membership_state":"in_use","password_hash":"replaced","retention_cancelled":true}),
                    },
                    Change {
                        kind: "user".into(),
                        id: user,
                        old: json!({"status":"invited"}),
                        new: json!({"status":"active","identity_id":identity}),
                    },
                    Change {
                        kind: "user.invitation".into(),
                        id: invitation,
                        old: json!({"status":"pending"}),
                        new: json!({"status":"accepted"}),
                    },
                ],
            ))
        })
    })
    .await
}
