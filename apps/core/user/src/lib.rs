//! Credentials, server sessions, preferences, and the user's notifications and bell.
mod account_agent;
mod account_ui;
mod accounts;
mod administration;
mod alert_agent;
mod alert_settings;
mod alerts;
pub use alerts::PRINCIPAL as NOTIFICATION_DELIVERY;
mod appearance;
mod bootstrap;
mod company_accounts;
mod company_context;
mod session_notice;
pub use company_context::{ChoiceRefusal, Switched};
mod contributions;
mod credential_attempts;
mod customers;
pub use customers::{
    customer_account, customer_accounts, customer_email_taken, person_customer_accounts,
    validate_customer, CustomerAccount, NewCustomer,
};
pub mod database_queries;
mod desk_list;
mod desks;
mod desks_agent;
mod desks_all;
mod directory;
mod door_audit;
mod factor_choice;
mod first_owner;
mod missing_desks;
pub use first_owner::{FirstOwnerError, OwnerChoice, OwnerReview, PreparedOwner};
mod history;
mod identity;
mod identity_lifecycle;
pub mod impersonation;
mod inbox;
pub use inbox::{PortalNotifications, PORTAL_PATH as PORTAL_NOTIFICATIONS_PATH};
mod invitation_company;
mod invitations_agent;
mod memberships;
mod notification_agent;
pub mod notifications;
mod operator_join;
pub use operator_join::JoinReview;
mod ownership;
mod ownership_agent;
mod panels;
pub mod password;
mod password_sign_in;
mod pin_reads;
mod preference_operations;
mod preferences;
mod privacy;
mod profile_agent;
mod query_operations;
mod query_ui;
mod records;
mod recovery_agent;
mod reset;
mod retention;
mod scim;
mod shared_load;
pub use shared_load::{
    claim_shared_load, has_shared_room, keep_shared_load, try_claim_shared_load, works_elsewhere,
};
mod shared_presence;
pub use shared_presence::{occupied_among, occupied_elsewhere, set_shared_presence};
mod sign_in;
mod sign_in_alert;
mod sign_in_identity;
mod sso;
mod staff_choices;
mod tenant_context;
mod tenant_owner;
pub use scim::{ScimError, ScimRequest, ScimResponse, ScimResult};
pub use sso::{
    ConfigurationError, ExternalIdentity, ExternalLogout, IdentityConfiguration, IdentityFuture,
    IdentityOutcome, IdentityProvider, IdentityPurpose, IdentityRedirect, IdentityRequest,
    ProviderAccess,
};
mod two_factor;
mod two_factor_ui;
pub use tenant_context::{
    AgentEntryRefusal, RotatedTenantSession, TenantChoice, TenantChoiceRefusal, TenantEntry,
    TenantSessionSwitch, TenantSwitchFuture,
};
pub use two_factor_ui::{PortalConfirm, PortalSetupPrompt, PortalTwoFactor};
pub use web::{PortalPassword, PORTAL_ACCOUNT_PATH, PORTAL_PASSWORD_PATH};
mod verification;
mod web;
mod wording;

pub(crate) use accounts::FieldError;
pub use accounts::{AccountError, AccountField, LandingPage, ProfileOutcome};
pub use administration::{
    list_users, Entry, Membership, Options, Page, Role, Sort, MAX_PAGE, MAX_ROLE_IDS,
    MAX_SEARCH_BYTES, PAGE_SIZES, PATH,
};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_security::{guard, Sessions};
pub use bootstrap::{
    validate_first_administrator, BootstrapAffiliation, FirstAdministrator,
    FirstAdministratorCreated, FirstAdministratorError, InstallationOwner, OperatorAccounts,
    OperatorCompany, OwnerClaim, OwnerClaimError,
};
pub use identity::{standing, Account, AccountLinks, AccountVerifier, Freeze, LinkError, Standing};
pub use identity_lifecycle::{
    IdentityLifecycleError, IdentityRecovery, RETENTION_DAYS_KEY as IDENTITY_RETENTION_DAYS_KEY,
};
pub use memberships::{
    Invitation, InvitationAcceptance, InvitationDelivery, InvitationError, InvitationInput,
    OpenInvitation, INVITATION_DAYS_KEY,
};
pub use notifications::{unread, Notifications};
pub use ownership::{OwnershipError, OwnershipOffer, OwnershipState, OFFER_MINUTES};
pub use password::PolicyViolation;
pub use pin_reads::{
    list_pins, normalize_label, normalize_url, pin_route_is_portable, pin_route_is_served, Pin,
};
pub use preferences::{presentation, PreferenceError, Presentation, MAX_PINS, THEMES, THEME_KEY};
pub use tenant_owner::{FirstTenantOwnerError, TenantOwnerTarget};
pub use two_factor::{
    customer_reset_requests, portal_return_path, recovery_customer_account, safe_return,
    Enrollment, RequestOutcome as TwoFactorResetRequest, TwoFactorEmailError, TwoFactorEmailReset,
    TwoFactorError, TwoFactorStatus, CONFIRM_PATH, PORTAL_CONFIRM_PATH,
    PORTAL_SETTINGS_PATH as PORTAL_TWO_FACTOR_PATH, PORTAL_SETUP_PATH,
    RESET_OPERATION as RESET_TWO_FACTOR_OPERATION, SETTINGS_PATH as TWO_FACTOR_PATH, SETUP_PATH,
};
pub use verification::{Signer, Verification};

pub const MIGRATION: (&str, &str) = ("002-user", include_str!("../migrations/002.sql"));
pub const CREDENTIALS_MIGRATION: (&str, &str) = (
    "core-user-003-credentials",
    include_str!("../migrations/003-credentials.sql"),
);
pub const PINS_MIGRATION: (&str, &str) = (
    "core-user-004-pins",
    include_str!("../migrations/004-pins.sql"),
);
pub const NOTIFICATIONS_MIGRATION: (&str, &str) = (
    "core-user-005-notifications",
    include_str!("../migrations/005-notifications.sql"),
);
pub const BOOTSTRAP_MIGRATION: (&str, &str) = (
    "core-user-006-bootstrap",
    include_str!("../migrations/006-bootstrap.sql"),
);
pub const OWNERSHIP_TRANSFER_MIGRATION: (&str, &str) = (
    "core-user-036-ownership-transfer",
    include_str!("../migrations/036-ownership-transfer.sql"),
);
pub const IDENTITY_MIGRATION: (&str, &str) = (
    "core-user-007-identity",
    include_str!("../migrations/007-identity.sql"),
);
pub const IMPERSONATION_MIGRATION: (&str, &str) = (
    "core-user-009-impersonation",
    include_str!("../migrations/009-impersonation.sql"),
);
pub const BOOTSTRAP_AFFILIATION_MIGRATION: (&str, &str) = (
    "core-user-010-bootstrap-affiliation",
    include_str!("../migrations/010-bootstrap-affiliation.sql"),
);
pub const MOVED_PINS_MIGRATION: (&str, &str) = (
    "core-user-011-moved-pins",
    include_str!("../migrations/011-moved-pins.sql"),
);
pub const TWO_FACTOR_MIGRATION: (&str, &str) = (
    "core-user-012-two-factor",
    include_str!("../migrations/012-two-factor.sql"),
);
pub const CREDENTIAL_ATTEMPTS_MIGRATION: (&str, &str) = (
    "core-user-018-credential-attempts",
    include_str!("../migrations/018-credential-attempts.sql"),
);
const ICON_RENAMES_MIGRATION: (&str, &str) = (
    "core-user-029-icon-renames",
    include_str!("../migrations/029-icon-renames.sql"),
);
const BARE_ICON_NAMES_MIGRATION: (&str, &str) = (
    "core-user-019-bare-icon-names",
    include_str!("../migrations/019-bare-icon-names.sql"),
);
const DATABASE_TABLE_PIN_ICONS_MIGRATION: (&str, &str) = (
    "core-user-021-database-table-pin-icons",
    include_str!("../migrations/021-database-table-pin-icons.sql"),
);
const PIN_WORKSPACE_ADDRESSES: (&str, &str) = (
    "core-user-023-pin-workspace-addresses",
    include_str!("../migrations/023-pin-workspace-addresses.sql"),
);
const ACCOUNT_KIND_MIGRATION: (&str, &str) = (
    "core-user-022-account-kind",
    include_str!("../migrations/022-account-kind.sql"),
);
pub const ANONYMISED_MIGRATION: (&str, &str) = (
    "core-user-027-anonymised",
    include_str!("../migrations/027-anonymised.sql"),
);
pub const SIGN_IN_IDENTITIES_MIGRATION: (&str, &str) = (
    "core-user-028-sign-in-identities",
    include_str!("../migrations/028-sign-in-identities.sql"),
);
pub const MEMBERSHIP_INVITATIONS_MIGRATION: (&str, &str) = (
    "core-user-030-membership-invitations",
    include_str!("../migrations/030-membership-invitations.sql"),
);
const TWO_FACTOR_IDENTITY_SEAL_MIGRATION: (&str, &str) = (
    "core-user-031-two-factor-identity-seal",
    include_str!("../migrations/031-two-factor-identity-seal.sql"),
);
const TENANT_OWNER_BOOTSTRAP_MIGRATION: (&str, &str) = (
    "core-user-032-tenant-owner-bootstrap",
    include_str!("../migrations/032-tenant-owner-bootstrap.sql"),
);
pub const PROFILE_IMAGE_KEY: &str = "ui.profile_image_asset_id";
pub const PROFILE_IMAGE_MAX_BYTES: u64 = 1024 * 1024;
/// The Media directory profile pictures are stored under.
pub(crate) const PROFILE_IMAGE_DIRECTORY: &str = "profile-images";
pub const TWO_FACTOR_RECOVERY_DROP: (&str, &str) = (
    "core-user-013-drop-two-factor-recovery",
    include_str!("../migrations/013-drop-two-factor-recovery.sql"),
);
pub const ACCOUNTS_MIGRATION: (&str, &str) = (
    "core-user-008-accounts",
    include_str!("../migrations/008-accounts.sql"),
);

/// Blocking Argon2id hash for seeds and tools; services use `password::hash`.
pub fn hash_password(password: &str) -> Result<String> {
    password::hash_blocking(password)
}

/// What a credential flow can refuse with, beyond infrastructure failures.
/// Pages map each variant to a field or flash message; none reveals whether
/// an account exists.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// Sign-in: unknown address, wrong password or malformed input, one answer.
    #[error("These credentials do not match our records.")]
    Rejected,
    /// Portal sign-in: the credential is right, but the customer's company is archived.
    #[error("This account's company is archived, so it can no longer sign in.")]
    CompanyArchived,
    /// Sign-in: the credential is right, but the account's tenant or Person no
    /// longer stands, or a customer's business affiliation no longer stands.
    #[error("This account is not attached to an active workspace.")]
    WorkspaceUnavailable,
    /// Sign-in: the password is right, but the company requires company sign-in for this account.
    #[error(
        "Your company requires company sign-in for this account. Use your company's sign-in address, or contact your administrator."
    )]
    CompanySignInRequired,
    #[error("is incorrect")]
    IncorrectPassword,
    #[error("{0}")]
    Policy(PolicyViolation),
    #[error("This link is invalid or has expired")]
    InvalidOrExpiredToken,
    #[error("Email is already verified")]
    AlreadyVerified,
    #[error("Email verification is not configured")]
    VerificationUnavailable,
    #[error("The email could not be sent")]
    Delivery,
    #[error(transparent)]
    Other(#[from] Error),
}
impl From<tokio_postgres::Error> for CredentialError {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}

/// A credential issued by sign-in. A pending token is never a session.
pub struct Login {
    pub token: String,
    pub csrf: String,
    pub pending: bool,
}
pub use sign_in::{PendingSignIn, PORTAL_SIGN_IN, SIGN_IN};

/// Global sign-in, continued through neutral admission policy.
pub async fn login(
    db: &mut Db,
    users: &UserService,
    email: &str,
    password: &str,
) -> std::result::Result<Login, CredentialError> {
    users
        .begin_sign_in(db, identity::Audience::Staff, None, email, password)
        .await
}

async fn logout(
    db: &mut Db,
    mutations: &bilibi_database::MutationBoundary,
    token: &str,
    csrf: &str,
    sessions: &Sessions,
) -> Result<()> {
    let client = db.get_mut().await?;
    let scope = guard(&**client, token, sessions).await?;
    if scope.csrf != csrf {
        door_audit::sign_out_refused(&**client, &scope).await;
        return Err(Error::Forbidden);
    }
    // Any signed-in session may end itself. Through Session, so every other
    // live page of this session is signed out and the account's
    // session-ended notice is recorded with the sign-out.
    let mut tx = mutations
        .begin(&mut *client, scope.mutation_context("session.sign_out"))
        .await?;
    sessions.delete(&mut tx, &scope, token).await?;
    tx.commit().await
}

pub struct UserService {
    pub sessions: std::sync::Arc<Sessions>,
    pub notifications: Notifications,
    pub(crate) notification_boundary: std::sync::Arc<bilibi_notifications::NotificationBoundary>,
    pub mutations: std::sync::Arc<MutationBoundary>,
    authentication: std::sync::Arc<bilibi_security::Authentication>,
    pub(crate) persons: std::sync::Arc<bilibi_person::PersonService>,
    pub(crate) affiliations: std::sync::Arc<bilibi_affiliation::AffiliationService>,
    mailer: std::sync::Arc<bilibi_mail::Mailer>,
    /// Mail sent after a write commits, on a unit of its own (ADR 38).
    background: std::sync::Arc<bilibi_database::Background>,
    /// 2FA proof and failure evidence, which must survive the caller's
    /// rollback (ADR 38).
    independent: std::sync::Arc<bilibi_database::Independent>,
    templates: std::sync::Arc<bilibi_templates::Templates>,
    settings: std::sync::Arc<bilibi_settings::Settings>,
    media: std::sync::Arc<bilibi_media::Media>,
    display: std::sync::Arc<bilibi_datetime::DisplayPolicy>,
    locales: std::sync::Arc<bilibi_locale::Locales>,
    signer: Signer,
    /// Public origin that emailed links point at (`APP_ORIGIN`).
    origin: String,
    identities: sso::Registry,
    sso_grants: std::sync::Arc<bilibi_authz::grants::Grants>,
    sso_parties: std::sync::Arc<bilibi_tenancy::PartyProofs>,
    pub(crate) step_up: std::sync::Arc<bilibi_step_up::StepUp>,
    pub(crate) records: std::sync::Arc<bilibi_records::Records>,
    staff_assignments: staff_choices::Assignments,
    pin_routes: Vec<&'static str>,
    tenant_switch: std::sync::OnceLock<std::sync::Arc<dyn TenantSessionSwitch>>,
    door_counts: std::sync::Arc<door_audit::DoorCounts>,
}
inventory::submit! {
    bilibi_module_registry::Module {
        id:"core/user",layer:bilibi_module_registry::Layer::Core,
        dependencies:&["base/table_columns", "base/authz_agent","base/integration","base/agent_api","base/labels","base/database","base/security","base/step_up","base/notifications","base/queue","base/tenancy","base/session","base/events","base/principal_directory","base/mail","base/templates","base/media","base/settings","base/datetime","base/locale","base/ui","base/audit","base/authz","base/menu","base/grid","base/dashboard","base/party_ids","base/records","base/personal_data","base/privacy","core/company","core/person","core/affiliation"],migrations:&[MIGRATION,CREDENTIALS_MIGRATION,PINS_MIGRATION,NOTIFICATIONS_MIGRATION,database_queries::MIGRATION,database_queries::DROP_PROMPT,BOOTSTRAP_MIGRATION,IDENTITY_MIGRATION,ACCOUNTS_MIGRATION,IMPERSONATION_MIGRATION,BOOTSTRAP_AFFILIATION_MIGRATION,MOVED_PINS_MIGRATION,TWO_FACTOR_MIGRATION,TWO_FACTOR_RECOVERY_DROP,sign_in::MIGRATION,sso::MIGRATION,sso::RUNTIME_MIGRATION,CREDENTIAL_ATTEMPTS_MIGRATION,BARE_ICON_NAMES_MIGRATION,scim::MIGRATION,DATABASE_TABLE_PIN_ICONS_MIGRATION,ACCOUNT_KIND_MIGRATION,PIN_WORKSPACE_ADDRESSES,("core-user-024-desks",include_str!("../migrations/024-desks.sql")),("core-user-025-tenant-accounts",include_str!("../migrations/025-tenant-accounts.sql")),("core-user-026-provider-step-up-proof",include_str!("../migrations/026-provider-step-up-proof.sql")),ANONYMISED_MIGRATION,SIGN_IN_IDENTITIES_MIGRATION,ICON_RENAMES_MIGRATION,MEMBERSHIP_INVITATIONS_MIGRATION,TWO_FACTOR_IDENTITY_SEAL_MIGRATION,TENANT_OWNER_BOOTSTRAP_MIGRATION,("core-user-033-portable-identity-authority",include_str!("../migrations/033-portable-identity-authority.sql")),("core-user-034-identity-lifecycle",include_str!("../migrations/034-identity-lifecycle.sql")),("core-user-035-two-factor-reset-requests",include_str!("../migrations/035-two-factor-reset-requests.sql")),OWNERSHIP_TRANSFER_MIGRATION,("core-user-037-operator-chosen-owner",include_str!("../migrations/037-operator-chosen-owner.sql")),("core-user-039-invitation-company",include_str!("../migrations/039-invitation-company.sql")),("core-user-040-shared-load",include_str!("../migrations/040-shared-load.sql")),("core-user-041-record-recents-user",include_str!("../migrations/041-record-recents-user.sql")),database_queries::SQL_PROVENANCE,("core-user-042-reconcile-staff-desks",include_str!("../migrations/042-reconcile-staff-desks.sql")),("core-user-043-shared-presence",include_str!("../migrations/043-shared-presence.sql")),("core-user-044-invitation-companies",include_str!("../migrations/044-invitation-companies.sql")),("core-user-045-profile-image-slots-backfill",include_str!("../migrations/045-profile-image-slots-backfill.sql")),("core-user-046-invitation-delivery",include_str!("../migrations/046-invitation-delivery.sql")),("core-user-047-owner-person-kind",include_str!("../migrations/047-owner-person-kind.sql")),("core-user-048-operator-joins",include_str!("../migrations/048-operator-joins.sql")),("core-user-049-notification-channels",include_str!("../migrations/049-notification-channels.sql")),("core-user-050-users-identity-index",include_str!("../migrations/050-users-identity-index.sql")),("core-user-051-alerts-sent-by",include_str!("../migrations/051-alerts-sent-by.sql")),("core-user-052-work-email",include_str!("../migrations/052-work-email.sql")),("core-user-053-user-keyed-desks",include_str!("../migrations/053-user-keyed-desks.sql")),("core-user-054-email-confirmation",include_str!("../migrations/054-email-confirmation.sql")),("core-user-055-email-assignment-version",include_str!("../migrations/055-email-assignment-version.sql")),("core-user-056-all-desks",include_str!("../migrations/056-all-desks.sql")),("core-user-057-archived-company-roles",include_str!("../migrations/057-archived-company-roles.sql"))],
        services:&[bilibi_module_registry::Service {id:"core/user.database_queries",factory:|services| {
            let queries = std::sync::Arc::new(database_queries::QueryService::new(services.get("base/database.mutations")?, services.get("base/tenancy.authentication")?));
            query_operations::bind(queries.clone())?;
            Ok(queries)
        }},bilibi_module_registry::Service {id:"core/user.query-pages",factory:|services| {
            Ok(std::sync::Arc::new(bilibi_ui::page::PageService(std::sync::Arc::new(query_ui::Pages {
                queries:services.get("core/user.database_queries")?, views:services.get(bilibi_grid::PAGE_VIEWS)?, contracts:services.get(bilibi_agent_api::page::SERVICE)?, display:services.get("base/datetime.display")?,locales:services.get("base/locale.locales")?,
            }))))
        }},bilibi_module_registry::Service {id:"core/user.accounts",factory:|services| {
            let notifications = Notifications::new(services.get(bilibi_queue::SERVICE)?);
            services.get::<bilibi_security::Authentication>("base/tenancy.authentication")?.bind(std::sync::Arc::new(AccountVerifier))?;
            services.get::<bilibi_notifications::NotificationBoundary>("base/notifications.sink")?.bind(std::sync::Arc::new(notifications.clone()))?;
            let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into()).trim_end_matches('/').to_owned();
            services.get::<bilibi_notifications::NotificationBoundary>("base/notifications.sink")?.register_channel(std::sync::Arc::new(alerts::Email { mailer: services.get("base/mail.mailer")?, templates: services.get(bilibi_templates::SERVICE)?, origin: origin.clone() }))?;
            services.get::<bilibi_principal_directory::PrincipalDirectory>("base/principal_directory.directory")?.bind("core/user", std::sync::Arc::new(directory::UserDirectory))?;
            privacy::bind(services.get("base/session.sessions")?, services.get(bilibi_records::SERVICE)?, services.get("base/authz.grants")?)?;
            services.get::<Sessions>("base/session.sessions")?.bind_end_notice(std::sync::Arc::new(session_notice::SessionNotice(services.get(bilibi_events::SERVICE)?)))?;
            let modules = bilibi_module_registry::discover()?;
            let catalog = bilibi_module_registry::Catalog::discover(&modules)?;
            let staff_assignments = staff_choices::Assignments::from_catalog(&catalog, &modules)?;
            use bilibi_module_registry::contributions::{Method, Route, ROUTES};
            let pin_routes = catalog.entries::<Route>(ROUTES)?.iter()
                .map(|entry| entry.get::<Route>())
                .filter_map(|route| match route {
                    Ok(route) if route.method == Method::Get && !route.access.portal() => Some(Ok(route.path)),
                    Ok(_) => None,
                    Err(error) => Some(Err(error)),
                })
                .collect::<bilibi_module_registry::Result<Vec<_>>>()?;
            let users = std::sync::Arc::new(UserService {records:services.get(bilibi_records::SERVICE)?,staff_assignments,pin_routes,identities:sso::Registry::default(),sso_grants:services.get("base/authz.grants")?,sso_parties:services.get("base/tenancy.parties")?,sessions:services.get("base/session.sessions")?,mutations:services.get("base/database.mutations")?,authentication:services.get("base/tenancy.authentication")?,persons:services.get(bilibi_person::SERVICE)?,affiliations:services.get(bilibi_affiliation::SERVICE)?,notification_boundary:services.get("base/notifications.sink")?,notifications,mailer:services.get("base/mail.mailer")?,background:services.get(bilibi_database::BACKGROUND)?,independent:services.get(bilibi_database::INDEPENDENT)?,templates:services.get(bilibi_templates::SERVICE)?,media:services.get(bilibi_media::SERVICE)?,settings:services.get("base/settings.store")?,display:services.get("base/datetime.display")?,locales:services.get("base/locale.locales")?,signer:Signer::from_hex(std::env::var("BILIBI_USER_SIGNING_KEY").ok().as_deref()),origin,step_up:services.get(bilibi_step_up::SERVICE)?,tenant_switch:std::sync::OnceLock::new(),door_counts:std::sync::Arc::new(door_audit::DoorCounts::default())});
            users.register_identity_provider("oidc", std::sync::Arc::new(sso::oidc::Oidc(services.get("base/integration.exchanges")?)))?;
            users.step_up.register(sso::factor::METHOD, std::sync::Arc::new(sso::factor::Factor(users.clone())))?;
            let authenticator = std::sync::Arc::new(two_factor::Authenticator(users.clone()));
            users.step_up.register(two_factor::METHOD, authenticator.clone())?;
            users.step_up.bind_session(authenticator)?;
            bilibi_company::bind_work_access(users.clone())?;
            desks_agent::bind(users.clone())?;
            account_agent::bind(users.clone())?;
            notification_agent::bind(users.clone())?;
            recovery_agent::bind(users.clone())?;
            ownership_agent::bind(users.clone())?;
            invitations_agent::bind(users.clone())?;
            preference_operations::bind(users.clone())?;
            profile_agent::bind(users.clone())?;
            reset::bind(users.settings.clone())?;
            two_factor::bind(users.clone())?;
            two_factor::register_emails(&users)?;
            sso::agent::bind(users.clone())?;
            Ok(users)
        }},
        bilibi_module_registry::Service{id:"core/user.sso-pages",factory:|services|Ok(std::sync::Arc::new(bilibi_ui::page::PageService(std::sync::Arc::new(sso::web::Pages{users:services.get("core/user.accounts")?,contracts:services.get(bilibi_agent_api::page::SERVICE)?}))))},
        bilibi_module_registry::Service {id:"core/user.pages",factory:|services| {
            Ok(std::sync::Arc::new(bilibi_ui::page::PageService(std::sync::Arc::new(web::Pages {users:services.get("core/user.accounts")?,views:services.get(bilibi_grid::PAGE_VIEWS)?,display:services.get("base/datetime.display")?,locales:services.get("base/locale.locales")?,grants:services.get("base/authz.grants")?,contracts:services.get(bilibi_agent_api::page::SERVICE)?,records:services.get(bilibi_records::SERVICE)?,labels:services.get(bilibi_labels::SERVICE)?,appearance_panels:appearance::panels()?}))))
        }}, bilibi_module_registry::Service {id:account_ui::PROFILE_SERVICE,factory:|services| {
            Ok(services.get::<bilibi_ui::page::PageService<bilibi_security::Scope, Error>>("core/user.pages")?)
        }}, bilibi_module_registry::Service {id:alerts::HANDLER,factory:|services| {
            let users = services.get::<UserService>("core/user.accounts")?;
            let email = std::sync::Arc::new(alerts::Email { mailer: users.mailer.clone(), templates: users.templates.clone(), origin: users.origin.clone() });
            Ok(std::sync::Arc::new(bilibi_queue::HandlerService(std::sync::Arc::new(alerts::Deliver {notices:users.notification_boundary.clone(),email,origin:users.origin.clone()}))))
        }}, bilibi_module_registry::Service {id:alerts::ENDED,factory:|services| {
            let users = services.get::<UserService>("core/user.accounts")?;
            Ok(std::sync::Arc::new(bilibi_queue::EndingService(std::sync::Arc::new(alerts::Failed {notifications:users.notifications.clone()}))))
        }}, bilibi_module_registry::Service {id:administration::SERVICE,factory:administration::service}],
    }
}

impl UserService {
    pub async fn login(
        &self,
        db: &mut Db,
        email: &str,
        password: &str,
    ) -> std::result::Result<Login, CredentialError> {
        self.begin_sign_in(db, identity::Audience::Staff, None, email, password)
            .await
    }
    /// Portable sign-in bound to a selected tenant membership. The target is
    /// only a selector after the shared password is proved; it grants no
    /// membership and unknown targets are indistinguishable from bad credentials.
    pub async fn login_to_tenant(
        &self,
        db: &mut Db,
        tenant: i64,
        email: &str,
        password: &str,
    ) -> std::result::Result<Login, CredentialError> {
        if tenant <= 0 {
            self.count_unproved_sign_in(identity::Audience::Staff, "unknown_address");
            return Err(CredentialError::Rejected);
        }
        self.begin_sign_in(db, identity::Audience::Staff, Some(tenant), email, password)
            .await
    }
    /// A customer's sign-in at the portal of `tenant`, which the caller
    /// resolved from the portal address the customer opened (ADR 16). Same
    /// proof as staff sign-in (hashing and its timing guard, the attempt
    /// lock, standing, the optional second factor through
    /// `core.user.portal_sign_in`), but it finds only that tenant's customer
    /// accounts. The host keeps the resulting session in the portal cookie.
    pub async fn portal_login(
        &self,
        db: &mut Db,
        tenant: i64,
        email: &str,
        password: &str,
    ) -> std::result::Result<Login, CredentialError> {
        if tenant <= 0 {
            self.count_unproved_sign_in(identity::Audience::Customer { tenant }, "unknown_address");
            return Err(CredentialError::Rejected);
        }
        self.begin_sign_in(
            db,
            identity::Audience::Customer { tenant },
            None,
            email,
            password,
        )
        .await
    }
    /// A customer ends its own portal session (ADR 16): the portal's
    /// sign-out, through Session, so every other live page of the session is
    /// signed out too.
    pub async fn portal_logout(&self, db: &mut Db, token: &str, csrf: &str) -> Result<()> {
        let client = db.get_mut().await?;
        let scope = self.sessions.check_portal(&**client, token).await?;
        if scope.csrf != csrf {
            door_audit::sign_out_refused(&**client, &scope).await;
            return Err(Error::Forbidden);
        }
        let mut tx = self
            .mutations
            .begin(&mut *client, scope.mutation_context("session.sign_out"))
            .await?;
        self.sessions.delete(&mut tx, &scope, token).await?;
        tx.commit().await
    }
    pub async fn logout(&self, db: &mut Db, token: &str, csrf: &str) -> Result<()> {
        let scope = {
            let client = db.get().await?;
            let scope = guard(&**client, token, &self.sessions).await?;
            if scope.csrf != csrf {
                door_audit::sign_out_refused(&**client, &scope).await;
                return Err(Error::Forbidden);
            }
            scope
        };
        self.forget_external_session(db, &scope, token).await?;
        logout(db, &self.mutations, token, csrf, &self.sessions).await
    }
}

// Role assignments use contracts. Other
// account, password, two-factor setup and notification events still write
// through the facade (`base/agent_api` page).
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, "core/user.pages", bilibi_module_registry::Provenance { module: "core/user", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: "core/user.pages",
    contracts: &[("invite", crate::invitations_agent::CREATE), ("save_field", crate::account_agent::UPDATE_ACCOUNT), ("delete", crate::account_agent::REMOVE_MEMBERSHIP), ("unlink", crate::account_agent::UPDATE_ACCOUNT), ("pick_person", crate::account_agent::UPDATE_ACCOUNT), ("link_account", crate::account_agent::UPDATE_ACCOUNT), ("assign_selected_roles", bilibi_authz_agent::PRINCIPAL_ROLE_SET), ("confirm_role_assignments", bilibi_authz_agent::PRINCIPAL_ROLE_SET), ("request_remove_role", bilibi_authz_agent::PRINCIPAL_ROLE_SET), ("remove_role", bilibi_authz_agent::PRINCIPAL_ROLE_SET), ("add_selected_capabilities", bilibi_authz_agent::PRINCIPAL_CAPABILITY_SET), ("request_deny_capability", bilibi_authz_agent::PRINCIPAL_CAPABILITY_SET), ("deny_capability", bilibi_authz_agent::PRINCIPAL_CAPABILITY_SET), ("request_remove_capability", bilibi_authz_agent::PRINCIPAL_CAPABILITY_SET), ("remove_capability", bilibi_authz_agent::PRINCIPAL_CAPABILITY_SET), ("send_recovery", crate::recovery_agent::SEND), ("request_offer_ownership", crate::ownership::START), ("request_accept_ownership", crate::ownership::ACCEPT), ("mark_read", crate::notification_agent::MARK_READ), ("mark_all_read", crate::notification_agent::MARK_ALL_READ), ("send_alert", crate::alert_agent::ALERT_COLLEAGUE), ("visit", crate::notification_agent::MARK_READ), ("keep_channels", crate::notification_agent::SET_CHANNEL), ("repair_desk", "core.user.desk.set"), ("desk_assign_many", "core.user.desk.set"), ("desk_confirm_remove", "core.user.desk.set"), ("desk_all_on", "core.user.desk.all.set"), ("desk_all_off", "core.user.desk.all.set"), ("desk_all_confirm_off", "core.user.desk.all.set")],
    pending: bilibi_module_registry::contributions::Pending::Multiple(&[
        bilibi_module_registry::contributions::Pending::HumanOnly {
            events: &[crate::account_agent::LINK_SELF, crate::account_agent::UNLINK_SELF],
            reason: "Replacing or removing the Person on your own account ends the session and AI connections used to authorize the change; linking one for the first time keeps them.",
        },
        bilibi_module_registry::contributions::Pending::HumanOnly {
            events: &["change-password", "start", "confirm", "move", "verify"],
            reason: "Password changes and authenticator setup and verification require the account holder.",
        },
    ]),
}) }

// Columns extend the list vocabulary.
bilibi_ui::record_fields! { "core/user", pub(crate) mod record_fields {
    NAME: bilibi_ui::RecordField::new("name", "Name", bilibi_ui::RecordFieldType::String),
    EMAIL: bilibi_ui::RecordField::new("email", "Email", bilibi_ui::RecordFieldType::String),
    PERSON_ID: bilibi_ui::RecordField::new("person_id", "Person", bilibi_ui::RecordFieldType::Integer).path("person.name"),
    EMAIL_VERIFIED_AT: bilibi_ui::RecordField::new("email_verified_at", "Email verified", bilibi_ui::RecordFieldType::DateTime),
    CREATED_AT: bilibi_ui::RecordField::new("created_at", "Created", bilibi_ui::RecordFieldType::DateTime),
    UPDATED_AT: bilibi_ui::RecordField::new("updated_at", "Updated", bilibi_ui::RecordFieldType::DateTime),
} }

pub use accounts::{LANDING_KEY, NAME_MAX};
pub use bootstrap::{BOOTSTRAP_ACTION, BOOTSTRAP_COMPLETED, CREATE_OWNER_PRINCIPAL};
pub use company_accounts::CompanyAccount;
pub use contributions::{
    CREATE, DELETE, DESK_MANAGE, INVITE, LIST, RESET_TWO_FACTOR, UPDATE, VIEW,
};
pub use staff_choices::{
    StaffAssignment, StaffChoice, StaffInlinePicker, ASSIGNMENTS, STAFF_CHOICE_MAX,
    STAFF_SEARCH_MAX,
};
#[doc(hidden)]
pub use {
    bilibi_module_registry::{Contribution, Provenance},
    inventory,
};
