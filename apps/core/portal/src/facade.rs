//! The Portal facade (ADR 16): each tenant's portal site, the
//! invitations staff send and their redemption. Staff writes take the sealed
//! staff scope and its capability inside the caller's audited transaction
//! (the operation contracts in `operations.rs` own review and commit); the
//! public reads and the redemption take the portal address the customer
//! opened, which names the tenant, and the emailed token, which names the
//! invitation. Accounts and credentials stay Core User's; portal roles stay
//! Authz's.
use crate::{INVITATION_DAYS_KEY, MANAGE, PORTAL_ROLE, VIEW};
use bilibi_affiliation::identity::account_standing as affiliation_standing;
use bilibi_authz::{authorize_key, grants::Grants};
use bilibi_database::{Change, Context, Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_mail::{Address, Mailer, Message};
use bilibi_party_ids::{AffiliationId, PersonId};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use bilibi_user::{AccountError, CustomerAccount, NewCustomer, UserService};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::SystemTime};
use tokio_postgres::{GenericClient, Row};

/// One field a write refused, worded for that field.
pub(crate) type FieldError = bilibi_agent_api::FieldError;
pub(crate) fn field(field: &'static str, message: impl Into<String>) -> FieldError {
    FieldError {
        field,
        message: message.into(),
    }
}
/// A write's answer: done, or the fields it refused.
pub type Checked<T> = std::result::Result<T, Vec<FieldError>>;

/// A tenant's portal as its pages see it: the public site it lives on
/// (`base/public`: its title, logo and whether it is on; off until staff turn
/// it on) and whether people may ask for an account there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub tenant: i64,
    pub address: String,
    pub title: String,
    pub enabled: bool,
    /// People may ask for an account (`/portal/register`).
    pub registration: bool,
    /// The logo, a public image in Media (`None` until one is set).
    pub logo_asset_id: Option<i64>,
    /// A signed Media link to the logo, filled by the reads a page uses
    /// (`portal_site`, `registration_site`, `site_of`); `None` elsewhere.
    pub logo_url: Option<String>,
    /// The version of the portal's own options (0 before the first save).
    pub version: i64,
}
impl Site {
    pub(crate) fn from_row(row: &Row) -> Self {
        Self {
            tenant: row.get("tenant_id"),
            address: row.get("address"),
            title: row.get("title"),
            enabled: row.get("enabled"),
            registration: row.get("registration"),
            logo_asset_id: row.get("logo_asset_id"),
            logo_url: None,
            version: row.get("version"),
        }
    }
    pub fn to_json(&self) -> Value {
        json!({"title": self.title, "enabled": self.enabled, "registration": self.registration, "version": self.version, "sign_in": "/portal/sign-in"})
    }
}
/// The public site joined with the portal's own options.
pub(crate) const SITE_SELECT: &str = "SELECT s.tenant_id,s.address,s.title,s.enabled,COALESCE(o.registration,false) AS registration,s.logo_asset_id,COALESCE(o.version,0) AS version FROM public_sites s LEFT JOIN customer_portal_options o ON o.tenant_id=s.tenant_id";

/// The portal's own options as staff set them; `version` is the one read,
/// and options changed since are refused.
#[derive(Clone, Debug, Default)]
pub struct OptionsInput {
    pub registration: bool,
    pub version: Option<i64>,
}

/// Where an invitation stands; derived when read, never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Accepted,
    Revoked,
    Expired,
    /// Open, but the relay refused its email.
    Undelivered,
    /// Open, but its email bounced.
    Bounced,
}
impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
            Self::Undelivered => "undelivered",
            Self::Bounced => "bounced",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Accepted => "Accepted",
            Self::Revoked => "Revoked",
            Self::Expired => "Expired",
            Self::Undelivered => "Not delivered",
            Self::Bounced => "Bounced",
        }
    }
    /// Its link still works: staff may resend or revoke it.
    pub fn open(self) -> bool {
        matches!(self, Self::Pending | Self::Undelivered | Self::Bounced)
    }
}

/// One invitation as staff read it. The token is never read back.
#[derive(Clone, Debug)]
pub struct Invitation {
    pub id: i64,
    pub email: String,
    pub name: String,
    pub person: PersonId,
    pub affiliation: Option<AffiliationId>,
    pub organisation: Option<i64>,
    pub status: Status,
    pub created_at: SystemTime,
    pub expires_at: SystemTime,
    pub user: Option<i64>,
}
const INVITATION_COLUMNS: &str = "id,email,name,person_id,affiliation_id,organisation_id,created_at,expires_at,user_id,CASE WHEN accepted_at IS NOT NULL THEN 'accepted' WHEN revoked_at IS NOT NULL THEN 'revoked' WHEN expires_at<=now() THEN 'expired' WHEN delivery='bounced' THEN 'bounced' WHEN delivery='undelivered' THEN 'undelivered' ELSE 'pending' END AS status";
impl Invitation {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: row.get("id"),
            email: row.get("email"),
            name: row.get("name"),
            person: PersonId::new(row.get("person_id")).map_err(|_| Error::Internal)?,
            affiliation: row
                .get::<_, Option<i64>>("affiliation_id")
                .map(AffiliationId::new)
                .transpose()
                .map_err(|_| Error::Internal)?,
            organisation: row.get("organisation_id"),
            status: match row.get::<_, &str>("status") {
                "accepted" => Status::Accepted,
                "revoked" => Status::Revoked,
                "expired" => Status::Expired,
                "undelivered" => Status::Undelivered,
                "bounced" => Status::Bounced,
                _ => Status::Pending,
            },
            created_at: row.get("created_at"),
            expires_at: row.get("expires_at"),
            user: row.get("user_id"),
        })
    }
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "email": self.email, "name": self.name,
            "person_id": self.person.get(),
            "affiliation_id": self.affiliation.map(AffiliationId::get),
            "company_id": self.organisation,
            "status": self.status.as_str(),
            "user_id": self.user,
        })
    }
}

/// What a staff member asks for when inviting a customer.
#[derive(Clone, Debug)]
pub struct InvitationInput {
    pub person: PersonId,
    pub affiliation: Option<AffiliationId>,
    pub name: String,
    pub email: String,
}

/// An open invitation as its accept page shows it, before anyone is signed in.
#[derive(Clone, Debug)]
pub struct OpenInvitation {
    pub name: String,
    pub email: String,
}

/// Why a customer could not accept an invitation.
#[derive(Debug)]
pub enum AcceptError {
    /// Unknown, used, revoked or expired link, or another portal's: one answer.
    Link,
    /// The fields the customer typed.
    Fields(Vec<FieldError>),
    /// The address already has a customer account here; sign in instead.
    Taken,
    Other(Error),
}
impl From<Error> for AcceptError {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

pub struct PortalService {
    pub(crate) mutations: Arc<MutationBoundary>,
    pub(crate) users: Arc<UserService>,
    pub(crate) grants: Arc<Grants>,
    pub(crate) authentication: Arc<Authentication>,
    pub(crate) mailer: Arc<Mailer>,
    /// Mail sent after a write commits, on a unit of its own (ADR 38).
    pub(crate) background: Arc<bilibi_database::Background>,
    pub(crate) templates: Arc<bilibi_templates::Templates>,
    pub(crate) delivery: crate::delivery::Desk,
    pub(crate) media: Arc<bilibi_media::Media>,
    pub(crate) settings: Arc<Settings>,
    pub(crate) events: Arc<bilibi_events::Events>,
    /// The public site (`base/public`): where customers sign in, and the
    /// address customer links use.
    pub(crate) public: Arc<bilibi_public::Public>,
}

pub(crate) fn digest(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}
pub(crate) fn new_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Internal)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
/// A token as `new_token` makes it, so nothing else reaches a query.
pub(crate) fn token_shaped(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}
pub(crate) fn normalize_email(email: &str) -> std::result::Result<String, FieldError> {
    let email = email.trim().to_lowercase();
    if email.is_empty() {
        return Err(field("email", "can't be blank"));
    }
    let shaped = email.len() <= 254
        && !email.chars().any(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));
    if shaped {
        Ok(email)
    } else {
        Err(field("email", "must be an email address"))
    }
}

impl PortalService {
    // ---- the portal site ---------------------------------------------------

    /// The scope's tenant's site, if one is set: `VIEW`.
    pub async fn site(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Option<Site>> {
        authorize_key(client, scope, VIEW).await?;
        site_of_tenant(client, scope.tenant()).await
    }
    /// The options as they would be saved: `MANAGE`, no write.
    pub async fn preview_options(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &OptionsInput,
    ) -> Result<Checked<(Option<Site>, Site)>> {
        authorize_key(client, scope, MANAGE).await?;
        let Some(before) = site_of_tenant(client, scope.tenant()).await? else {
            return Ok(Err(vec![field(
                "site",
                "set up the public site first (Administration, Public site)",
            )]));
        };
        let after = Site {
            registration: input.registration,
            version: before.version + 1,
            ..before.clone()
        };
        Ok(Ok((Some(before), after)))
    }
    /// Sets whether people may ask for an account on the portal: `MANAGE`.
    /// The site itself (title, logo, on or off) is the public site's.
    pub async fn set_options_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &OptionsInput,
    ) -> Result<Checked<Site>> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        let tenant = scope.tenant();
        let Some(before) = site_of_tenant(tx.sql(), tenant).await? else {
            return Ok(Err(vec![field(
                "site",
                "set up the public site first (Administration, Public site)",
            )]));
        };
        let current: Option<i64> = tx
            .sql()
            .query_opt(
                "SELECT version FROM customer_portal_options WHERE tenant_id=$1 FOR UPDATE",
                &[&tenant],
            )
            .await?
            .map(|row| row.get(0));
        if input
            .version
            .is_some_and(|version| version != current.unwrap_or(0))
        {
            return Ok(Err(vec![field(
                "version",
                "has changed since this edit began",
            )]));
        }
        let registration = input.registration;
        let old = json!({"registration": before.registration});
        let version = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO customer_portal_options(tenant_id,registration) VALUES($1,$2) ON CONFLICT (tenant_id) DO UPDATE SET registration=excluded.registration,version=customer_portal_options.version+1,updated_at=now() RETURNING version",
                            &[&tenant, &registration],
                        )
                        .await?;
                    let change = Change {
                        kind: "portal.options".into(),
                        id: tenant,
                        old,
                        new: json!({"registration": registration}),
                    };
                    Ok((row.get::<_, i64>(0), vec![change]))
                })
            })
            .await?;
        Ok(Ok(Site {
            registration,
            version,
            ..before
        }))
    }

    /// The logo to put in the portal's pages: a signed Media link to the
    /// site's image, or `None` when it has none or Media cannot serve it (a
    /// page without its logo is still a page). Public: the tenant and the
    /// asset come from the site record, never from the request.
    pub async fn logo_url(&self, db: &Db, site: &Site) -> Option<String> {
        let asset = site.logo_asset_id?;
        let client = db.get().await.ok()?;
        self.media
            .tenant_stream_url(&**client, site.tenant, asset)
            .await
            .ok()
    }

    /// The portal of the public site a request reached, while it is on.
    /// Public: anyone on the site reads the title it brands. A site that is
    /// off is `None`, so its pages answer 404.
    pub async fn portal_site(
        &self,
        db: &Db,
        site: &bilibi_public::PublicScope,
    ) -> Result<Option<Site>> {
        let client = db.get().await?;
        let found = site_of_tenant(&**client, site.tenant())
            .await?
            .filter(|site| site.enabled);
        Ok(self.with_logo(db, found).await)
    }

    /// The signed-in customer's own portal site, for its layout and links;
    /// the host refuses the portal's pages while it is off.
    pub async fn site_of(&self, db: &Db, portal: &PortalScope) -> Result<Option<Site>> {
        let client = db.get().await?;
        let site = site_of_tenant(&**client, portal.scope().tenant()).await?;
        Ok(self.with_logo(db, site).await)
    }
    pub(crate) async fn with_logo(&self, db: &Db, site: Option<Site>) -> Option<Site> {
        let mut site = site?;
        site.logo_url = self.logo_url(db, &site).await;
        Some(site)
    }

    // ---- invitations -------------------------------------------------------

    /// The tenant's invitations, newest first: `VIEW`.
    pub async fn invitations(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        page: i64,
        size: i64,
    ) -> Result<(Vec<Invitation>, i64)> {
        authorize_key(client, scope, VIEW).await?;
        let (page, size) = (page.max(1), size.clamp(1, 100));
        let tenant = scope.tenant();
        let rows = client
            .query(
                &format!("SELECT {INVITATION_COLUMNS} FROM customer_invitations WHERE tenant_id=$1 ORDER BY id DESC LIMIT $2 OFFSET $3"),
                &[&tenant, &size, &((page - 1) * size)],
            )
            .await?;
        let total: i64 = client
            .query_one(
                "SELECT count(*) FROM customer_invitations WHERE tenant_id=$1",
                &[&tenant],
            )
            .await?
            .get(0);
        Ok((
            rows.iter()
                .map(Invitation::from_row)
                .collect::<Result<_>>()?,
            total,
        ))
    }

    /// One Person's invitations (newest first) and customer accounts, for the
    /// portal-access panel on its record: `VIEW`.
    pub async fn person_access(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        person: PersonId,
    ) -> Result<(Vec<Invitation>, Vec<CustomerAccount>)> {
        authorize_key(client, scope, VIEW).await?;
        let rows = client
            .query(
                &format!("SELECT {INVITATION_COLUMNS} FROM customer_invitations WHERE tenant_id=$1 AND person_id=$2 ORDER BY id DESC LIMIT 50"),
                &[&scope.tenant(), &person.get()],
            )
            .await?;
        Ok((
            rows.iter()
                .map(Invitation::from_row)
                .collect::<Result<_>>()?,
            bilibi_user::person_customer_accounts(client, scope, person).await?,
        ))
    }

    /// The checks an invitation passes before it is written, on the caller's
    /// connection or transaction: the portal site is set, the Person stands,
    /// the affiliation is the Person's, the address is free.
    /// The address customer links use: the tenant's public site, while it
    /// is on and has a primary hostname.
    pub(crate) async fn public_origin(
        &self,
        client: &(impl GenericClient + Sync),
        tenant: i64,
    ) -> Result<Option<String>> {
        self.public.origin(client, tenant).await
    }

    async fn check_invitation(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &InvitationInput,
    ) -> Result<Checked<(String, String, Option<i64>, Site)>> {
        let mut errors = Vec::new();
        let name = input.name.trim().to_owned();
        if name.is_empty() {
            errors.push(field("name", "can't be blank"));
        } else if name.chars().count() > 255 || name.contains('\0') {
            errors.push(field("name", "should be at most 255 character(s)"));
        }
        let email = normalize_email(&input.email)
            .map_err(|error| errors.push(error))
            .ok();
        let tenant = scope.tenant();
        let Some(site) = site_of_tenant(client, tenant).await? else {
            errors.push(field(
                "site",
                "set up the public site before inviting customers",
            ));
            return Ok(Err(errors));
        };
        if !site.enabled {
            errors.push(field(
                "site",
                "turn the public site on before inviting customers",
            ));
            return Ok(Err(errors));
        }
        if self.public_origin(client, tenant).await?.is_none() {
            errors.push(field(
                "site",
                "give the public site a hostname before inviting customers",
            ));
            return Ok(Err(errors));
        }
        if !bilibi_person::account_standing(client, tenant, input.person).await? {
            errors.push(field(
                "person_id",
                "is not a current person of this workspace",
            ));
        } else if bilibi_person::read_person(client, scope, input.person)
            .await?
            .kind
            != bilibi_person::PersonKind::Human
        {
            // An agent Person acts through Agent Access, never the portal.
            errors.push(field("person_id", "Choose a person, not an agent."));
        }
        let mut organisation = None;
        if let Some(affiliation) = input.affiliation {
            match affiliation_standing(client, tenant, affiliation).await? {
                Some((owner, company)) if owner == input.person => {
                    organisation = Some(company.get())
                }
                Some(_) => errors.push(field("affiliation_id", "belongs to another person")),
                None => errors.push(field("affiliation_id", "is not a current affiliation")),
            }
        }
        if let Some(email) = &email {
            if bilibi_user::customer_email_taken(client, scope, email).await? {
                errors.push(field("email", "already has a customer account"));
            }
        }
        if !errors.is_empty() {
            return Ok(Err(errors));
        }
        Ok(Ok((name, email.expect("checked"), organisation, site)))
    }
    /// The invitation as it would be sent: `MANAGE`, the same checks, no write.
    pub async fn preview_invitation(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &InvitationInput,
    ) -> Result<Checked<Value>> {
        authorize_key(client, scope, MANAGE).await?;
        let (name, email, organisation, site) =
            match self.check_invitation(client, scope, input).await? {
                Ok(checked) => checked,
                Err(errors) => return Ok(Err(errors)),
            };
        let replaces = client
            .query_opt(
                "SELECT id FROM customer_invitations WHERE tenant_id=$1 AND email=$2 AND accepted_at IS NULL AND revoked_at IS NULL",
                &[&scope.tenant(), &email],
            )
            .await?
            .map(|row| row.get::<_, i64>(0));
        Ok(Ok(json!({
            "summary": format!("Invite {name} <{email}> to {}", site.title),
            "name": name, "email": email,
            "person_id": input.person.get(),
            "affiliation_id": input.affiliation.map(AffiliationId::get),
            "company_id": organisation,
            "replaces": replaces,
        })))
    }
    /// Sends an invitation: `MANAGE`. An open invitation to the same address
    /// is revoked first, so its link stops working. The email leaves only
    /// once the caller's transaction commits; its token is never read back.
    pub async fn invite_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &InvitationInput,
    ) -> Result<Checked<Invitation>> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        // The Person is locked as the account binder locks it, so it cannot
        // retire between this check and the commit.
        if bilibi_person::lock_for_account_binding(tx, scope, input.person)
            .await
            .is_err()
        {
            return Ok(Err(vec![field(
                "person_id",
                "is not a current person of this workspace",
            )]));
        }
        let (name, email, organisation, site) =
            match self.check_invitation(tx.sql(), scope, input).await? {
                Ok(checked) => checked,
                Err(errors) => return Ok(Err(errors)),
            };
        let days = self
            .settings
            .get(tx.sql(), scope, Target::Tenant, INVITATION_DAYS_KEY)
            .await?
            .value
            .as_i64()
            .unwrap_or(7)
            .clamp(1, 60) as i32;
        let token = new_token()?;
        let hash = digest(&token);
        let (tenant, inviter) = (scope.tenant(), scope.user());
        let (person, affiliation) = (
            input.person.get(),
            input.affiliation.map(AffiliationId::get),
        );
        let (insert_name, insert_email) = (name.clone(), email.clone());
        let invitation = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let mut changes = Vec::new();
                    for row in sql
                        .query(
                            "UPDATE customer_invitations SET revoked_at=now() WHERE tenant_id=$1 AND email=$2 AND accepted_at IS NULL AND revoked_at IS NULL RETURNING id",
                            &[&tenant, &insert_email],
                        )
                        .await?
                    {
                        changes.push(Change {
                            kind: "portal.invitation".into(),
                            id: row.get(0),
                            old: json!({"status": "pending"}),
                            new: json!({"status": "revoked", "reason": "replaced"}),
                        });
                    }
                    let row = sql
                        .query_one(
                            &format!("INSERT INTO customer_invitations(tenant_id,email,name,person_id,affiliation_id,organisation_id,token_hash,invited_by,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,now()+make_interval(days => $9::int)) RETURNING {INVITATION_COLUMNS}"),
                            &[&tenant, &insert_email, &insert_name, &person, &affiliation, &organisation, &hash, &inviter, &days],
                        )
                        .await?;
                    let invitation = Invitation::from_row(&row)?;
                    changes.push(Change {
                        kind: "portal.invitation".into(),
                        id: invitation.id,
                        old: Value::Null,
                        new: json!({"person_id": person, "affiliation_id": affiliation, "company_id": organisation, "status": "pending"}),
                    });
                    Ok((invitation, changes))
                })
            })
            .await?;
        let days_text = days.to_string();
        let days_unit = if days == 1 { "day" } else { "days" };
        let wording = self.templates.platform_wording(
            crate::wording::INVITATION,
            &[
                ("site_title", bilibi_templates::Value::Text(&site.title)),
                ("days", bilibi_templates::Value::Text(&days_text)),
                ("days_unit", bilibi_templates::Value::Text(days_unit)),
            ],
        )?;
        let link = format!(
            "{}/portal/accept/{token}",
            self.public_origin(tx.sql(), site.tenant)
                .await?
                .ok_or(Error::Invalid)?,
        );
        let mut message = Message::text(
            Address::new(Some(&name), &email).map_err(|_| Error::Invalid)?,
            wording["subject"].clone(),
            crate::wording::around_link(&wording, &link),
        );
        // A mail adapter's bounce report finds the invitation by this tag.
        message.extra_headers.push((
            bilibi_mail::REFERENCE_HEADER.to_owned(),
            bilibi_mail::reference(crate::delivery::REFERENCE_KIND, &invitation.id.to_string()),
        ));
        let (mailer, id, desk) = (self.mailer.clone(), invitation.id, self.delivery.clone());
        let background = self.background.clone();
        tx.after_commit(move || {
            background.spawn("a customer invitation email", move |mut unit| async move {
                let db = &mut unit;
                if let Err(error) = mailer
                    .deliver_linked_for(db, tenant, &message, Some(&link))
                    .await
                {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "mail: customer invitation {id} was not delivered: {error}"
                    );
                    // The relay refused it: staff are told, and can invite again.
                    if let Err(error) = desk
                        .record(db, id, None, crate::delivery::Failure::Undelivered)
                        .await
                    {
                        bilibi_module_registry::server_log!(
                            Warning,
                            "mail: customer invitation {id} could not be marked: {error}"
                        );
                    }
                }
            });
        });
        Ok(Ok(invitation))
    }
    /// The invitation as it stands before a revoke: `MANAGE`, no write.
    pub async fn preview_revoke(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Checked<Invitation>> {
        authorize_key(client, scope, MANAGE).await?;
        let invitation = invitation(client, scope.tenant(), id, false)
            .await?
            .ok_or(Error::NotFound)?;
        Ok(match invitation.status {
            status if status.open() => Ok(invitation),
            _ => Err(vec![field("id", "is no longer pending")]),
        })
    }
    /// Revokes a pending invitation: `MANAGE`. Its link stops working; an
    /// account already made from an accepted one is not touched.
    pub async fn revoke_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<Checked<Invitation>> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        let tenant = scope.tenant();
        let before = invitation(tx.sql(), tenant, id, true)
            .await?
            .ok_or(Error::NotFound)?;
        if !before.status.open() {
            return Ok(Err(vec![field("id", "is no longer pending")]));
        }
        let revoked = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            &format!("UPDATE customer_invitations SET revoked_at=now() WHERE tenant_id=$1 AND id=$2 RETURNING {INVITATION_COLUMNS}"),
                            &[&tenant, &id],
                        )
                        .await?;
                    let revoked = Invitation::from_row(&row)?;
                    let change = Change {
                        kind: "portal.invitation".into(),
                        id,
                        old: json!({"status": "pending"}),
                        new: json!({"status": "revoked"}),
                    };
                    Ok((revoked, vec![change]))
                })
            })
            .await?;
        Ok(Ok(revoked))
    }

    /// One invitation of the tenant: `VIEW`.
    pub async fn invitation(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Invitation> {
        authorize_key(client, scope, VIEW).await?;
        invitation(client, scope.tenant(), id, false)
            .await?
            .ok_or(Error::NotFound)
    }

    // ---- customer accounts -------------------------------------------------

    /// The tenant's customer accounts, newest first: `VIEW`.
    pub async fn accounts(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        page: i64,
        size: i64,
    ) -> Result<(Vec<CustomerAccount>, i64)> {
        authorize_key(client, scope, VIEW).await?;
        bilibi_user::customer_accounts(client, scope, page, size).await
    }
    /// The account as it stands before a revoke or restore: `MANAGE`, no write.
    pub async fn preview_access(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        user: i64,
        active: bool,
    ) -> Result<Checked<CustomerAccount>> {
        authorize_key(client, scope, MANAGE).await?;
        let account = bilibi_user::customer_account(client, scope, user, false)
            .await?
            .ok_or(Error::NotFound)?;
        Ok(if account.active == active {
            Err(vec![field(
                "id",
                if active {
                    "already has portal access"
                } else {
                    "has no portal access to revoke"
                },
            )])
        } else {
            Ok(account)
        })
    }
    /// Revokes (`active` false) or restores a customer's portal access:
    /// `MANAGE`. Core User suspends the account and ends its sessions, or lets
    /// it sign in again.
    pub async fn set_access_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        user: i64,
        active: bool,
    ) -> Result<Checked<CustomerAccount>> {
        authorize_key(tx.sql(), scope, MANAGE).await?;
        let before = bilibi_user::customer_account(tx.sql(), scope, user, false)
            .await?
            .ok_or(Error::NotFound)?;
        if before.active == active {
            return Ok(Err(vec![field(
                "id",
                if active {
                    "already has portal access"
                } else {
                    "has no portal access to revoke"
                },
            )]));
        }
        Ok(Ok(self
            .users
            .set_customer_active_in(tx, scope, user, active)
            .await?))
    }

    // ---- redemption --------------------------------------------------------

    /// The open invitation a link names on the public site a request
    /// reached, for its accept page. Unknown, used, revoked, expired and
    /// another site's links are all `None`.
    pub async fn open_invitation(
        &self,
        db: &Db,
        site: &bilibi_public::PublicScope,
        token: &str,
    ) -> Result<Option<OpenInvitation>> {
        if !token_shaped(token) {
            return Ok(None);
        }
        let client = db.get().await?;
        Ok(client
            .query_opt(
                "SELECT i.name,i.email FROM customer_invitations i JOIN public_sites s ON s.tenant_id=i.tenant_id JOIN tenants t ON t.id=i.tenant_id WHERE s.enabled AND i.token_hash=$1 AND s.tenant_id=$2 AND i.accepted_at IS NULL AND i.revoked_at IS NULL AND i.expires_at>now() AND t.deleted_at IS NULL AND t.status='active'",
                &[&digest(token), &site.tenant()],
            )
            .await?
            .map(|row| OpenInvitation {
                name: row.get(0),
                email: row.get(1),
            }))
    }
    /// Redeems an invitation: Core User creates the customer account (its
    /// address verified by this link) under the invitation's Person and
    /// affiliation, Authz gives it the portal role, and the invitation
    /// closes, all in one transaction attributed to this module. The
    /// customer then signs in at the portal; no session is made here.
    pub async fn accept(
        &self,
        db: &mut Db,
        site: &bilibi_public::PublicScope,
        token: &str,
        name: &str,
        password: &str,
    ) -> std::result::Result<(), AcceptError> {
        if !token_shaped(token) {
            return Err(AcceptError::Link);
        }
        let errors = bilibi_user::validate_customer(name, password);
        if !errors.is_empty() {
            return Err(AcceptError::Fields(
                errors
                    .into_iter()
                    .map(|error| field(error.field, error.message))
                    .collect(),
            ));
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        let hash = digest(token);
        let row = client
            .query_opt(
                "SELECT i.id,i.tenant_id FROM customer_invitations i JOIN public_sites s ON s.tenant_id=i.tenant_id WHERE s.enabled AND i.token_hash=$1 AND s.tenant_id=$2",
                &[&hash, &site.tenant()],
            )
            .await
            .map_err(Error::from)?
            .ok_or(AcceptError::Link)?;
        let (id, tenant): (i64, i64) = (row.get(0), row.get(1));
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, PRINCIPAL, "core.portal.invitation.accept"),
            )
            .await?;
        // Locked and re-read: a racing redemption or revoke loses.
        let open = tx
            .sql()
            .query_opt(
                "SELECT email,person_id,affiliation_id FROM customer_invitations WHERE tenant_id=$1 AND id=$2 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at>now() FOR UPDATE",
                &[&tenant, &id],
            )
            .await
            .map_err(Error::from)?
            .ok_or(AcceptError::Link)?;
        let email: String = open.get(0);
        let person = PersonId::new(open.get(1)).map_err(|_| Error::Internal)?;
        let affiliation = open
            .get::<_, Option<i64>>(2)
            .map(AffiliationId::new)
            .transpose()
            .map_err(|_| Error::Internal)?;
        let user = match self
            .users
            .create_customer_in(
                &mut tx,
                &NewCustomer {
                    name,
                    email: &email,
                    password,
                    person,
                    affiliation,
                },
            )
            .await
        {
            Ok(user) => user,
            Err(AccountError::Validation(errors)) => {
                if errors.iter().any(|error| error.field == "email") {
                    return Err(AcceptError::Taken);
                }
                return Err(AcceptError::Fields(
                    errors
                        .into_iter()
                        .map(|error| field(error.field, error.message))
                        .collect(),
                ));
            }
            // The Person retired, the affiliation ended or its company was
            // archived since the invitation: the link no longer leads anywhere.
            Err(AccountError::NotFound | AccountError::PersonMismatch | AccountError::Archived) => {
                return Err(AcceptError::Link)
            }
            Err(AccountError::Access(error)) => return Err(error.into()),
            Err(_) => return Err(Error::Internal.into()),
        };
        let customer = PortalScope::seal(
            self.authentication
                .authenticate(tx.sql(), tenant, user, String::new())
                .await?,
        )?;
        self.grants
            .assign_portal_role_in(&mut tx, &customer, PORTAL_ROLE)
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE customer_invitations SET accepted_at=now(),user_id=$3 WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id, &user],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: "portal.invitation".into(),
                        id,
                        old: json!({"status": "pending"}),
                        new: json!({"status": "accepted", "user_id": user}),
                    }],
                ))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Who audit names for a redemption: this module, acting on the invitation a
/// staff member made, since the customer has no account until it commits.
pub(crate) const PRINCIPAL: &str = "portal";

pub(crate) async fn site_of_tenant(
    client: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<Option<Site>> {
    Ok(client
        .query_opt(&format!("{SITE_SELECT} WHERE s.tenant_id=$1"), &[&tenant])
        .await?
        .map(|row| Site::from_row(&row)))
}
async fn invitation(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    id: i64,
    lock: bool,
) -> Result<Option<Invitation>> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    client
        .query_opt(
            &format!("SELECT {INVITATION_COLUMNS} FROM customer_invitations WHERE tenant_id=$1 AND id=$2{lock}"),
            &[&tenant, &id],
        )
        .await?
        .map(|row| Invitation::from_row(&row))
        .transpose()
}
