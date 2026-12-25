//! The walkthrough fixture: the fixed tenants, accounts, roles and companies
//! the examples and slice proofs sign in with. It is not product data: only
//! examples depend on this crate, and only a disposable, freshly migrated
//! database may receive it. `install` is idempotent and refuses a database
//! that already has accounts but not the fixture's, so it never lands on a
//! real install (`bilibi-web seed` provisions those).
//!
//! Tenant 1 is the platform operator. Its accounts are `manager`, `viewer`,
//! `staff` and `admin@example.test` (ids 1-4), `ai@agent.my` (id 6, the
//! operator's `core_admin`) and `contractor@example.test` (id 7, staff); tenant
//! 2 has `manager@other.example.test` (id 5). Sign-in is by email alone and
//! every account's password is [`PASSWORD`]. Tenant 1 has 62 companies (ids
//! 1-62, company 1 primary); tenant 2 has company 100. The manager and the
//! contractor are Persons affiliated with Companies 001 and 002, and the AI
//! Agent account is an agent Person; the others stay unlinked.
//!
//! `install` writes SQL only, so any example can link it. The fixture's
//! capabilities and roles are not product vocabulary; an example that checks
//! them declares them itself, in its own crate, with
//! [`walkthrough_vocabulary!`] (the `companies.view`/`companies.update` keys
//! and the four roles holding them) and, when it links the whole app, also
//! [`walkthrough_module_roles!`] (what those roles hold in the Core modules,
//! imports, Grid's reference tables and Workflow delivery). Reconciling system roles
//! rewrites each role to its contributed set, so an example that reconciles
//! needs both.
use bilibi_database::{Db, Error, Result};

#[doc(hidden)]
pub use {bilibi_authz as authz, bilibi_module_registry as registry, inventory};

/// Every fixture account's password.
pub const PASSWORD: &str = "bilibi-dev";
// Argon2id of PASSWORD with Bilibi's default parameters; the fixture needs no
// User crate, so it stores the hash rather than computing it.
const PASSWORD_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$IzxDGAZriFfri+utaEOyhg$doAWJE1WIWBZMcskenqPXFdkVlPTz06pEmmjX51GKV0";

const ACCOUNTS: [(i64, i64, &str, &str); 7] = [
    (1, 1, "Ada Manager", "manager@example.test"),
    (2, 1, "Lee Viewer", "viewer@example.test"),
    (3, 1, "Sam Staff", "staff@example.test"),
    (4, 1, "Alex Admin", "admin@example.test"),
    (5, 2, "Other Manager", "manager@other.example.test"),
    (6, 1, "AI Agent", "ai@agent.my"),
    (7, 1, "Kim Contractor", "contractor@example.test"),
];

/// Installs the fixture into a migrated disposable database, or refuses one
/// that already holds other accounts.
pub async fn install(db: &mut Db) -> Result<()> {
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    // A rerun finds the fixture's first account (examples may add their own
    // accounts beside it); any other database with accounts is refused.
    let installed = tx
        .query_opt(
            "SELECT 1 FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.id=1 AND u.tenant_id=1 AND i.email='manager@example.test'",
            &[],
        )
        .await?
        .is_some();
    let accounts: i64 = tx
        .query_one("SELECT count(*) FROM users", &[])
        .await?
        .get(0);
    if !installed && accounts > 0 {
        eprintln!(
            "The walkthrough fixture needs a freshly migrated disposable database; this one already has {accounts} account(s). Create a new database and run only `bilibi-web migrate` on it."
        );
        return Err(Error::Invalid);
    }
    tx.batch_execute(include_str!("fixture.sql")).await?;
    for (id, tenant, name, email) in ACCOUNTS {
        tx.execute(
            "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE VALUES($1,'staff',$3,$4,$2) ON CONFLICT DO NOTHING",
            &[&id, &tenant, &email, &PASSWORD_HASH],
        )
        .await?;
        tx.execute(
            "INSERT INTO users(id,tenant_id,identity_id,name) VALUES($1,$2,$1,$3) ON CONFLICT DO NOTHING",
            &[&id, &tenant, &name],
        )
        .await?;
    }
    tx.batch_execute(include_str!("operator.sql")).await?;
    // The nightly run is a site in another zone (scripts/run-walkthroughs.sh).
    if let Some(zone) = std::env::var("WALKTHROUGH_ZONE")
        .ok()
        .filter(|zone| !zone.is_empty())
    {
        tx.execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) SELECT 'localization.timezone',id,'tenant',id,to_jsonb($1::text),false FROM tenants WHERE id IN (1,2) ON CONFLICT DO NOTHING",
            &[&zone],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Stores the instance role (`development`, `staging` or `production`) as
/// the install seed and Instance settings do. A migrated database without
/// it is Production. Off development, step-up is enforced and the dev
/// mailbox refuses to send (`base/mail`), so an example that follows an
/// emailed link stores `development` first, and one that also proves a
/// step-up refusal stores `production` again before it.
pub async fn set_instance_role(db: &Db, role: &str) -> Result<()> {
    db.get()
        .await?
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('instance.role',0,'global',0,to_jsonb($1::text),false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&role],
        )
        .await?;
    Ok(())
}

/// The walkthrough's own checking connection: a connection of its own,
/// outside the pool, so the walkthrough can look at and arrange the database
/// beside the unit of work it drives (ADR 38). Only a walkthrough's `main`
/// opens one; it derefs to the `tokio_postgres::Client`.
pub struct Checking(Checked);
#[doc(hidden)]
pub struct Checked(tokio_postgres::Client);
impl std::ops::Deref for Checking {
    type Target = Checked;
    fn deref(&self) -> &Checked {
        &self.0
    }
}
impl std::ops::DerefMut for Checking {
    fn deref_mut(&mut self) -> &mut Checked {
        &mut self.0
    }
}
impl std::ops::Deref for Checked {
    type Target = tokio_postgres::Client;
    fn deref(&self) -> &tokio_postgres::Client {
        &self.0
    }
}
impl std::ops::DerefMut for Checked {
    fn deref_mut(&mut self) -> &mut tokio_postgres::Client {
        &mut self.0
    }
}
impl Checking {
    /// The client's own transaction, found before any trait method of the
    /// same name an example has in scope.
    pub async fn transaction(
        &mut self,
    ) -> std::result::Result<tokio_postgres::Transaction<'_>, tokio_postgres::Error> {
        self.0 .0.transaction().await
    }
}
/// Opens the walkthrough's checking connection to `DATABASE_URL`.
pub async fn checking() -> Result<Checking> {
    let url = std::env::var("DATABASE_URL").map_err(|_| Error::Invalid)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "a walkthrough's own checking connection stays outside the pool it drives (ADR 38)"
    )]
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls).await?;
    tokio::spawn(connection);
    Ok(Checking(Checked(client)))
}

/// Another session's open transaction, for a walkthrough that proves how
/// the app behaves behind a lock it does not hold. It runs in a task of its
/// own on a unit of its own (ADR 38), as another person's request would; the
/// walkthrough's own unit never waits on it.
pub struct Held {
    release: tokio::sync::oneshot::Sender<()>,
    ended: tokio::task::JoinHandle<Result<()>>,
}
impl Held {
    /// Opens a transaction on a new unit, runs `sql` in it (for example a
    /// `SELECT ... FOR UPDATE`), and keeps it open until [`Held::release`].
    pub async fn open(pool: &bilibi_database_pool::Pool, sql: &str) -> Result<Self> {
        let (opened, open) = tokio::sync::oneshot::channel::<Result<()>>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (pool, sql) = (pool.clone(), sql.to_owned());
        let ended = tokio::spawn(async move {
            let mut unit = pool.open();
            let begun: Result<_> = async {
                let client = unit.get_mut().await?;
                let tx = client.transaction().await?;
                tx.batch_execute(&sql).await?;
                Ok(tx)
            }
            .await;
            let tx = match begun {
                Ok(tx) => {
                    let _ = opened.send(Ok(()));
                    tx
                }
                Err(error) => {
                    let _ = opened.send(Err(Error::Internal));
                    return Err(error);
                }
            };
            let _ = released.await;
            tx.rollback().await?;
            Ok(())
        });
        open.await.map_err(|_| Error::Internal)??;
        Ok(Self { release, ended })
    }
    /// Rolls the other session's transaction back and waits for it to end.
    pub async fn release(self) -> Result<()> {
        let _ = self.release.send(());
        self.ended.await.map_err(|_| Error::Internal)?
    }
}

/// Runs two units of work at once, each on a unit of its own in a task of its
/// own, as two people's requests race (ADR 38): neither task's unit waits on
/// the other's, and their statements really run side by side.
pub async fn race<FA, A, RA, FB, B, RB>(
    pool: &bilibi_database_pool::Pool,
    a: FA,
    b: FB,
) -> Result<(RA, RB)>
where
    FA: FnOnce(Db) -> A + Send + 'static,
    A: std::future::Future<Output = RA> + Send + 'static,
    RA: Send + 'static,
    FB: FnOnce(Db) -> B + Send + 'static,
    B: std::future::Future<Output = RB> + Send + 'static,
    RB: Send + 'static,
{
    let (a, b) = tokio::join!(tokio::spawn(a(pool.open())), tokio::spawn(b(pool.open())));
    Ok((
        a.map_err(|_| Error::Internal)?,
        b.map_err(|_| Error::Internal)?,
    ))
}

/// Declares the fixture's `companies.view` and `companies.update`
/// capabilities and its `manager`, `viewer`, `clerk` and grant-all `admin`
/// roles in the expanding example's own crate. The manager and clerk edit,
/// the viewer reads. The clerk is not the contributed Staff role (`staff`).
#[macro_export]
macro_rules! walkthrough_vocabulary {
    () => {
        $crate::inventory::submit! { $crate::registry::Contribution::new($crate::authz::VOCABULARY, "walkthrough.fixture", $crate::registry::Provenance { module: "base/authz", source: file!(), line: line!() }, &$crate::authz::VocabularyContribution {
            domains: &["companies"],
            verbs: &[],
            capabilities: &[$crate::authz::CapabilityDefinition::tenant("companies.view"), $crate::authz::CapabilityDefinition::tenant("companies.update")],
            roles: &[
                $crate::authz::RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false, capabilities: &["companies.view", "companies.update"] },
                $crate::authz::RoleDefinition { code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false, capabilities: &["companies.view"] },
                $crate::authz::RoleDefinition { code: "clerk", name: "clerk", description: "Walkthrough fixture role", grant_all: false, capabilities: &["companies.view", "companies.update"] },
                $crate::authz::RoleDefinition { code: "admin", name: "admin", description: "Walkthrough fixture role", grant_all: true, capabilities: &[] },
            ],
            system_principals: &[],
        }) }
    };
}

/// What the fixture roles hold in Company, Person, Affiliation, Address, User,
/// imports, Grid's reference tables and Workflow delivery: the manager administers any
/// company of the tenant, the clerk edits, the viewer reads. Only for an example
/// that links the whole app, since every key must be declared; expand
/// [`walkthrough_vocabulary!`] beside it.
#[macro_export]
macro_rules! walkthrough_module_roles {
    () => {
        $crate::inventory::submit! { $crate::registry::Contribution::new($crate::authz::VOCABULARY, "walkthrough.fixture.modules", $crate::registry::Provenance { module: "base/authz", source: file!(), line: line!() }, &$crate::authz::VocabularyContribution {
            domains: &[],
            verbs: &[],
            capabilities: &[],
            roles: &[
                $crate::authz::RoleDefinition { code: "manager", name: "manager", description: "Walkthrough fixture role", grant_all: false, capabilities: &[
                    "admin.company.view", "admin.company.list", "admin.company.create", "admin.company.update", "admin.company.delete", "admin.company.tenant-wide.manage",
                    "admin.person.list", "admin.person.view", "admin.person.create", "admin.person.update", "admin.person.retire", "admin.person.system.manage",
                    "admin.affiliation.list", "admin.affiliation.view", "admin.affiliation.create", "admin.affiliation.update", "admin.affiliation.unlink", "admin.affiliation.prove",
                    "admin.address.view", "admin.address.list", "admin.address.create", "admin.address.update", "admin.address.delete",
                    "admin.user.list", "admin.user.view", "admin.user.create", "admin.user.update", "admin.user.delete", "admin.user.desk.manage",
                    "admin.import.view", "admin.import.create", "admin.export.view", "admin.bulk-update.view", "admin.person.import", "admin.person.export", "admin.person.bulk-update", "admin.affiliation.import",
                    "grid.reference.view",
                ] },
                $crate::authz::RoleDefinition { code: "clerk", name: "clerk", description: "Walkthrough fixture role", grant_all: false, capabilities: &[
                    "admin.company.view", "admin.company.list", "admin.company.update",
                    "admin.person.list", "admin.person.view", "admin.person.create", "admin.person.update",
                    "admin.affiliation.list", "admin.affiliation.view", "admin.affiliation.create", "admin.affiliation.update",
                    "admin.address.view", "admin.address.list", "admin.address.create", "admin.address.update",
                    "admin.user.list", "admin.user.view",
                    "grid.reference.view",
                ] },
                $crate::authz::RoleDefinition { code: "viewer", name: "viewer", description: "Walkthrough fixture role", grant_all: false, capabilities: &[
                    "admin.company.view", "admin.company.list", "admin.person.list", "admin.person.view", "admin.affiliation.list", "admin.affiliation.view",
                    "admin.address.view", "admin.address.list", "admin.user.list", "admin.user.view", "grid.reference.view",
                ] },
            ],
            system_principals: &[],
        }) }
    };
}
