//! Disposable walkthrough and live server for a customer's notifications on
//! the portal (`/portal/notifications`): Core User's list over the customer's
//! own sealed scope, mounted by Core Portal.
//!
//! A module tells two customers something through `NotificationBoundary`.
//! Each reads only their own on the page, the home links to the page with the
//! unread count, marking read is audited as the customer, another customer's
//! notification answers not found, View details follows a link only into the
//! portal, and a staff scope is no portal proof.
//!
//! Run the automated walkthrough:
//! ```sh
//! BILIBI_PORTAL_NOTIFICATIONS_DEMO=disposable DATABASE_URL=... \
//!   cargo run -p bilibi-web --example portal-notifications-walkthrough --locked
//! ```
//! Or keep serving afterwards for a browser, with the customers' site on its
//! own listener (sign in at `/portal/sign-in` as `ana.notices@example.test`):
//! ```sh
//! BILIBI_PORTAL_NOTIFICATIONS_DEMO=disposable DATABASE_URL=... APP_ORIGIN=https://... \
//!   cargo run -p bilibi-web --example portal-notifications-walkthrough --locked -- \
//!   --serve 127.0.0.1:4380 https://portal.example.localhost 127.0.0.1:4381
//! ```
use bilibi_authz::grants::Grants;
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_notifications::{Notice, NotificationBoundary};
use bilibi_person::PersonId;
use bilibi_portal::{NOTIFICATIONS_PATH, PORTAL_ROLE};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, PageRequest, PageService};
use bilibi_user::NewCustomer;
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

/// The customers' site address; `--serve` names its hostname.
const SITE: &str = "acme";

struct Fixture {
    boundary: Arc<MutationBoundary>,
    auth: Arc<Authentication>,
    grants: Arc<Grants>,
    sink: Arc<NotificationBoundary>,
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
    ) -> AnyResult<PortalScope> {
        db.get()
            .await?
            .execute(
                "INSERT INTO persons(id,tenant_id,code,name,kind,email) VALUES($1,1,$2,$3,'human',$4) ON CONFLICT DO NOTHING",
                &[&person, &format!("portal_notices_{person}"), &name, &email],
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
                    password: bilibi_walkthrough_fixture::PASSWORD,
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
        Ok(portal)
    }
    /// What a module does to tell a customer something.
    async fn tell(&self, db: &mut Db, portal: &PortalScope, notice: &Notice) -> AnyResult<i64> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(client, self.admin.mutation_context("walkthrough.tell"))
            .await?;
        self.sink
            .notify(&mut tx, &self.admin, &[portal.scope().user()], notice)
            .await?;
        let id = tx
            .sql()
            .query_one(
                "SELECT max(id) FROM notifications WHERE tenant_id=1 AND user_id=$1",
                &[&portal.scope().user()],
            )
            .await?
            .get(0);
        tx.commit().await?;
        Ok(id)
    }
    /// A portal page mounted for `portal` as the live transport mounts it,
    /// after `event` when given.
    async fn page(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        operation: &'static str,
        event: Option<Value>,
    ) -> Result<LiveBody, Error> {
        let (path, query) = (HashMap::new(), HashMap::new());
        let mut state = self
            .pages
            .0
            .mount(PageRequest {
                db,
                operation,
                scope: Some(portal),
                path: &path,
                query: &query,
                body: &[],
                framed: false,
            })
            .await?
            .ok_or(Error::Internal)?;
        let input = match &event {
            Some(value) => LiveInput::Event(value),
            None => LiveInput::Refresh,
        };
        state
            .update(LiveRequest {
                db,
                scope: portal,
                credential: "",
                input,
            })
            .await
    }
}

async fn unread(db: &Db, portal: &PortalScope) -> AnyResult<i64> {
    Ok(db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1 AND read_at IS NULL",
            &[&portal.scope().user()],
        )
        .await?
        .get(0))
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    // The explicit opt-in protects normal development data from fixture writes.
    if std::env::var("BILIBI_PORTAL_NOTIFICATIONS_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_PORTAL_NOTIFICATIONS_DEMO=disposable on a disposable database".into(),
        );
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
    let admin_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let fixture = Fixture {
        boundary: app.services.get("base/database.mutations")?,
        auth: app.services.get("base/tenancy.authentication")?,
        grants,
        sink: app.services.get("base/notifications.sink")?,
        pages: app.services.get("core/portal.portal")?,
        admin: admin.clone(),
    };
    let ana = fixture
        .customer(&app, db, (950, "Ana Rahman", "ana.notices@example.test"))
        .await?;
    let ben = fixture
        .customer(&app, db, (951, "Ben Ong", "ben.notices@example.test"))
        .await?;

    // 1. Nothing to read yet.
    let home = fixture.page(db, &ana, "home", None).await?.html;
    let list = fixture.page(db, &ana, "notifications", None).await?.html;
    assert!(!home.contains("portal-home-notifications"));
    assert!(list.contains("Notifications"));
    println!("ok   a customer with no notification opens an empty Notifications page, and the home says nothing");

    // 2. A module tells each customer something through the boundary.
    let order = fixture
        .tell(
            db,
            &ana,
            &Notice::new("Your order has shipped")
                .kind("walkthrough.order")
                .body("It left our warehouse today.")
                .url("/portal/account")
                .icon("notify"),
        )
        .await?;
    let staff_link = fixture
        .tell(
            db,
            &ana,
            &Notice::new("A link out of the portal").url("/dashboard"),
        )
        .await?;
    let bens = fixture
        .tell(db, &ben, &Notice::new("Ben's invoice is ready"))
        .await?;
    let home = fixture.page(db, &ana, "home", None).await?.html;
    let list = fixture.page(db, &ana, "notifications", None).await?.html;
    assert!(home.contains("portal-home-notifications") && home.contains("2 unread notifications"));
    assert!(home.contains(&format!("href=\"{NOTIFICATIONS_PATH}?filter=unread\"")));
    assert!(list.contains("Your order has shipped") && list.contains("A link out of the portal"));
    assert!(!list.contains("Ben&#x27;s invoice") && !list.contains("Ben's invoice"));
    let bens_list = fixture.page(db, &ben, "notifications", None).await?.html;
    assert!(
        bens_list.contains("invoice is ready") && !bens_list.contains("Your order has shipped")
    );
    println!("ok   each customer lists only their own notifications, and the home links to the page with the unread count");

    // 3. Another customer's notification is not found, and stays unread.
    let stolen = fixture
        .page(
            db,
            &ana,
            "notifications",
            Some(json!({"type": "mark_read", "id": bens.to_string()})),
        )
        .await;
    assert!(matches!(stolen, Err(Error::NotFound)));
    assert_eq!(unread(db, &ben).await?, 1);
    println!(
        "ok   marking another customer's notification read answers not found and changes nothing"
    );

    // 4. View details marks read as the customer and follows a portal link.
    let visited = fixture
        .page(
            db,
            &ana,
            "notifications",
            Some(json!({"type": "visit", "id": order.to_string()})),
        )
        .await?;
    assert_eq!(visited.redirect.as_deref(), Some("/portal/account"));
    assert_eq!(unread(db, &ana).await?, 1);
    let audited: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND actor_type='user' AND actor_id=$1 \
             AND actor_role='customer' AND auditable_type='notification' AND auditable_id=$2 AND event='updated'",
            &[&ana.scope().user(), &order.to_string()],
        )
        .await?
        .get(0);
    assert_eq!(audited, 1);
    println!("ok   View details marks the notification read, audited as the customer, and opens its portal link");

    // 5. A link that is not a portal address is never followed.
    let stayed = fixture
        .page(
            db,
            &ana,
            "notifications",
            Some(json!({"type": "visit", "id": staff_link.to_string()})),
        )
        .await?;
    assert!(stayed.redirect.is_none());
    assert_eq!(unread(db, &ana).await?, 0);
    let home = fixture.page(db, &ana, "home", None).await?.html;
    assert!(!home.contains("portal-home-notifications"));
    println!("ok   a link out of the portal is marked read and not followed; the home's unread line is gone");

    // 6. Mark all as read touches only the customer's own.
    fixture
        .tell(db, &ana, &Notice::new("Your booking is confirmed"))
        .await?;
    fixture
        .page(
            db,
            &ana,
            "notifications",
            Some(json!({"type": "mark_all_read"})),
        )
        .await?;
    assert_eq!(unread(db, &ana).await?, 0);
    assert_eq!(unread(db, &ben).await?, 1);
    println!(
        "ok   Mark all as read clears the customer's own unread notifications and nobody else's"
    );

    // 7. Staff are not customers.
    assert!(PortalScope::seal(admin.clone()).is_err());
    println!("ok   a staff scope cannot be sealed as a customer's proof");

    // Optional live server for a browser: staff, then the customers' site.
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--serve") {
        let bind = args.next().unwrap_or_else(|| "127.0.0.1:4380".into());
        fixture
            .tell(
                db,
                &ana,
                &Notice::new("Your replacement is on its way")
                    .body("We sent it by courier today.")
                    .url("/portal/account"),
            )
            .await?;
        if let (Some(public_origin), Some(public_bind)) = (args.next(), args.next()) {
            let host = public_origin
                .split("://")
                .nth(1)
                .unwrap_or(&public_origin)
                .to_owned();
            let public_site = app
                .services
                .get::<bilibi_base::public::Public>(bilibi_base::public::SERVICE)?;
            let client = db.get_mut().await?;
            let mut tx = fixture
                .boundary
                .begin(client, admin.mutation_context("walkthrough.site"))
                .await?;
            public_site
                .set_site_in(
                    &mut tx,
                    &admin,
                    &bilibi_base::public::SiteInput {
                        address: SITE.into(),
                        title: "Acme support".into(),
                        enabled: Some(true),
                        ..bilibi_base::public::SiteInput::default()
                    },
                )
                .await?
                .map_err(|e| format!("site refused: {e:?}"))?;
            public_site
                .add_hostname_in(&mut tx, &admin, &host, true)
                .await?
                .map_err(|e| format!("hostname refused: {e:?}"))?;
            tx.commit().await?;
            let public_app = app.clone().at_public_site(&public_origin);
            let listener = tokio::net::TcpListener::bind(&public_bind).await?;
            tokio::spawn(async move {
                if let Err(error) =
                    axum::serve(listener, bilibi_web::public_router(public_app)).await
                {
                    eprintln!("public site stopped: {error}");
                }
            });
            println!("Public site listening at {public_origin}");
        }
        db.release();
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        println!("READY {bind}");
        axum::serve(listener, bilibi_web::staff_router(app)).await?;
    }
    Ok(())
}
