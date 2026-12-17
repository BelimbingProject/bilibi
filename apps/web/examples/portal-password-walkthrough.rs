//! Disposable walkthrough for a customer's password change on the portal
//! (`/portal/account/password`): Core User's password page drawn for a
//! customer and `change_portal_password`, mounted by Core Portal.
//!
//! A customer changes the password from their portal session: this session
//! stays and the customer's other session ends. A staff session is refused on
//! the portal's change and a portal session on the staff change. A wrong
//! current password changes nothing and counts on the 2FA step-up counter:
//! the fifth failure locks the change, even with the right password, and a
//! success resets the count.
//!
//! ```sh
//! BILIBI_PORTAL_PASSWORD_DEMO=disposable DATABASE_URL=... \
//!   cargo run -p bilibi-web --example portal-password-walkthrough --locked
//! ```
use bilibi_authz::grants::Grants;
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_person::PersonId;
use bilibi_portal::{PASSWORD_PATH, PORTAL_ROLE};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_user::{CredentialError, NewCustomer};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const OLD: &str = bilibi_walkthrough_fixture::PASSWORD;
const NEW: &str = "Smith-pass-2027";

struct Fixture {
    boundary: Arc<MutationBoundary>,
    auth: Arc<Authentication>,
    grants: Arc<Grants>,
    pages: Arc<PageService<PortalScope, Error>>,
    admin: Scope,
}

impl Fixture {
    /// A customer account for a new person, holding the portal role.
    async fn customer(
        &self,
        app: &bilibi_web::App,
        db: &mut Db,
        (person, name, email): (i64, &str, &str),
    ) -> AnyResult<()> {
        db.get()
            .await?
            .execute(
                "INSERT INTO persons(id,tenant_id,code,name,kind,email) VALUES($1,1,$2,$3,'human',$4) ON CONFLICT DO NOTHING",
                &[&person, &format!("portal_password_{person}"), &name, &email],
            )
            .await?;
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(client, self.admin.mutation_context("walkthrough.customer"))
            .await?;
        let user = app
            .user
            .create_customer_in(
                &mut tx,
                &NewCustomer {
                    name,
                    email,
                    password: OLD,
                    person: PersonId::new(person)?,
                    affiliation: None,
                },
            )
            .await?;
        let portal = PortalScope::seal(
            self.auth
                .authenticate(tx.sql(), 1, user, String::new())
                .await?,
        )?;
        self.grants
            .assign_portal_role_in(&mut tx, &portal, PORTAL_ROLE)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    /// The password page mounted for the session `token` as the portal's
    /// live transport mounts it, after a `change-password` event.
    async fn change(
        &self,
        app: &bilibi_web::App,
        db: &mut Db,
        token: &str,
        (current, new): (&str, &str),
    ) -> Result<LiveBody, Error> {
        let portal = app.security.guard_portal(db, token).await?;
        let (path, query) = (HashMap::new(), HashMap::new());
        let mut state = self
            .pages
            .0
            .mount(PageRequest {
                db,
                operation: "password",
                scope: Some(&portal),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or(Error::Internal)?;
        let event = json!({
            "type": "change-password",
            "password_change[current_password]": current,
            "password_change[password]": new,
            "password_change[password_confirmation]": new,
        });
        state
            .update(LiveRequest {
                db,
                scope: &portal,
                credential: token,
                input: LiveInput::Event(&event),
            })
            .await
    }
}

/// The stored password hash of the customer signing in with `email`.
async fn hash(db: &Db, email: &str) -> AnyResult<String> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT password_hash FROM user_identities WHERE email=$1",
            &[&email],
        )
        .await?
        .get(0))
}

/// Failures on the sign-in's step-up counter (the one the 2FA checks use).
async fn step_up_failures(db: &Db, email: &str) -> AnyResult<i32> {
    Ok(db
        .get()
        .await?
        .query_opt(
            "SELECT a.failures FROM user_credential_attempts a JOIN user_identities i ON i.id=a.identity_id WHERE i.email=$1 AND a.kind='step_up'",
            &[&email],
        )
        .await?
        .map_or(0, |row| row.get(0)))
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    // The explicit opt-in protects normal development data from fixture writes.
    if std::env::var("BILIBI_PORTAL_PASSWORD_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_PORTAL_PASSWORD_DEMO=disposable on a disposable database".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://127.0.0.1:4380".into());
    let app = bilibi_web::App::new(&pool, &origin)?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let admin_email = "admin@example.test";
    let admin_login = app.user.login(db, admin_email, OLD).await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let fixture = Fixture {
        boundary: app.services.get("base/database.mutations")?,
        auth: app.services.get("base/tenancy.authentication")?,
        grants,
        pages: app.services.get("core/portal.portal")?,
        admin,
    };
    let john = "john.smith@example.test";
    let mary = "mary.lee@example.test";
    fixture
        .customer(&app, db, (970, "John Smith", john))
        .await?;
    fixture.customer(&app, db, (971, "Mary Lee", mary)).await?;
    assert_eq!(PASSWORD_PATH, "/portal/account/password");

    // 1. Each door takes only its own kind of session.
    let here = app.user.portal_login(db, 1, john, OLD).await?;
    let before = hash(db, john).await?;
    let staff_hash = hash(db, admin_email).await?;
    let staff_on_portal = app
        .user
        .change_portal_password(db, &admin_login.token, &admin_login.csrf, OLD, NEW)
        .await;
    let portal_on_staff = app
        .user
        .change_password(db, &here.token, &here.csrf, OLD, NEW)
        .await;
    assert!(matches!(
        staff_on_portal,
        Err(CredentialError::Other(Error::Unauthorized))
    ));
    assert!(matches!(
        portal_on_staff,
        Err(CredentialError::Other(Error::Unauthorized))
    ));
    assert_eq!(hash(db, admin_email).await?, staff_hash);
    assert_eq!(hash(db, john).await?, before);
    println!("ok   a staff session is refused on the portal's password change, and a portal session on the staff change; neither password changes");

    // 2. A wrong current password changes nothing and is counted.
    let refused = fixture
        .change(&app, db, &here.token, ("not-the-password", NEW))
        .await?
        .html;
    assert!(refused.contains("Current password is incorrect."));
    assert_eq!(hash(db, john).await?, before);
    assert_eq!(step_up_failures(db, john).await?, 1);
    println!("ok   a wrong current password changes nothing, shows Current password is incorrect, and counts one failure");

    // 3. The right one changes it from this portal session: this session
    //    stays, the customer's other session ends, the count starts again.
    let elsewhere = app.user.portal_login(db, 1, john, OLD).await?;
    let changed = fixture
        .change(&app, db, &here.token, (OLD, NEW))
        .await?
        .html;
    assert!(changed.contains("Password changed. You are signed out everywhere else."));
    assert_ne!(hash(db, john).await?, before);
    assert!(app.security.guard_portal(db, &here.token).await.is_ok());
    assert!(app
        .security
        .guard_portal(db, &elsewhere.token)
        .await
        .is_err());
    assert_eq!(step_up_failures(db, john).await?, 0);
    assert!(matches!(
        app.user.portal_login(db, 1, john, OLD).await,
        Err(CredentialError::Rejected)
    ));
    assert!(app.user.portal_login(db, 1, john, NEW).await.is_ok());
    println!("ok   the portal session changes the password: it stays signed in, the other session ends, the old password no longer signs in and the new one does");

    // 4. Five wrong tries lock the change, even with the right password.
    let mary_login = app.user.portal_login(db, 1, mary, OLD).await?;
    let mary_before = hash(db, mary).await?;
    for _ in 0..5 {
        assert!(matches!(
            app.user
                .change_portal_password(
                    db,
                    &mary_login.token,
                    &mary_login.csrf,
                    "not-the-password",
                    NEW
                )
                .await,
            Err(CredentialError::IncorrectPassword)
        ));
    }
    let locked = fixture
        .change(&app, db, &mary_login.token, (OLD, NEW))
        .await?
        .html;
    assert!(locked.contains("Too many failed attempts. Try again in 15 minute(s)."));
    assert_eq!(hash(db, mary).await?, mary_before);
    assert!(app
        .security
        .guard_portal(db, &mary_login.token)
        .await
        .is_ok());
    println!("ok   the fifth wrong current password locks the change for 15 minutes on the 2FA counter; the right password is then refused and nothing changes");
    Ok(())
}
