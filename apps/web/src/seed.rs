//! The development seed and the production
//! seed command. Neither runs at application boot.
//!
//! A fresh development database gets the installed production seeds, then
//! the platform operator: tenant [`TENANT_NAME`], its primary company
//! [`COMPANY_NAME`] and `ai@agent.my` holding the grant-all `core_admin`
//! system role, then the modules' development sample data. An app maker
//! launch instead starts with the application company and no samples.
//!
//! The administrator bootstrap happens once: its `user_bootstrap` receipt
//! stops every repeat, which leaves the account,
//! its password, its roles and the samples as the operator left them. A
//! database that holds other accounts, or a platform operator, without that
//! receipt is refused: no existing account is promoted.
//!
//! The administrator works in the operator's company. Once
//! per receipt, Core User gives the administrator an explicit desk in that
//! company (`bilibi_user::bootstrap`) and does not create a contact, including
//! on a database bootstrapped before that step existed. A settled receipt is
//! never revisited.
use bilibi_authz::grants::Grants;
use bilibi_base::audit::{record_action, Attribution};
use bilibi_company::{self as primary, NewCompany, ProvisionOutcome};
use bilibi_database::{Db, Error, Result};
use bilibi_user::BootstrapAffiliation;
use serde_json::json;
use tokio_postgres::Transaction;

pub const TENANT_NAME: &str = "Bilibi local development";
pub const COMPANY_NAME: &str = "Bilibi Development";
const COMPANY_CODE: &str = "bilibi_dev";
const ADMIN_NAME: &str = "AI Agent";
pub const ADMIN_EMAIL: &str = "ai@agent.my";
const MAKER_EMAIL: &str = "admin@example.test";

/// Only suggest a known local login. Never expose a real owner's address
/// from an existing installation or suggest a renamed account.
pub async fn launcher_login(db: &Db, app: &crate::App) -> Result<Option<&'static str>> {
    if std::env::var_os("BILIBI_DEV_ASSETS").is_none()
        || app.instance(db).await?.role != bilibi_system_instance::Role::Dev
    {
        return Ok(None);
    }
    let client = db.get().await?;
    let row = client.query_opt(
        "SELECT b.admin_email FROM user_bootstrap b JOIN users u ON u.tenant_id=b.tenant_id AND u.id=b.user_id \
         JOIN user_identities i ON i.id=u.identity_id AND i.email=b.admin_email WHERE b.admin_email IN ($1,$2)",
        &[&ADMIN_EMAIL, &MAKER_EMAIL],
    ).await?;
    Ok(row.map(|row| {
        if row.get::<_, &str>(0) == MAKER_EMAIL {
            MAKER_EMAIL
        } else {
            ADMIN_EMAIL
        }
    }))
}

/// The development administrator's first password; repeats never reset it.
pub const DEVELOPMENT_PASSWORD: &str = "bilibi-dev";

enum Bootstrap {
    Created {
        modules: usize,
    },
    /// The receipt's administrator: the local login, or the owner
    /// `create-owner` made on this database.
    AlreadyCompleted(String),
    Refused(&'static str),
}

/// `bilibi-web seed [--at-startup]`. The plain command reports everything
/// and fails on a refusal. `--at-startup`, as `./bilibi start` runs it
/// on every launch, prints only what changed and reports a refusal without
/// failing, so the server still starts. The launcher updates built-in roles
/// in its own step before running the development seed.
pub async fn seed(pool: &bilibi_database_pool::Pool, at_startup: bool) -> Result<()> {
    // This command's unit of work (ADR 38).
    let mut unit = pool.open();
    let db = &mut unit;
    let app = crate::App::new(pool, "http://localhost")?;
    for run in production_runs(db, &app).await? {
        if run.applied || !at_startup {
            println!(
                "{}: {}",
                if run.applied { "applied" } else { "skipped" },
                run.version
            );
        }
    }
    if !at_startup {
        reconcile_roles(db, &app).await?;
    }
    let company = std::env::var("BILIBI_DEV_COMPANY")
        .ok()
        .filter(|_| at_startup);
    let company = company
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let email = if company.is_some() {
        MAKER_EMAIL
    } else {
        ADMIN_EMAIL
    };
    match bootstrap(db, &app, company, email).await? {
        Bootstrap::Created { modules } => println!(
            "Development seed ready: administrator created, user {email} (created). Password: {DEVELOPMENT_PASSWORD}. {modules} module sample seed(s)."
        ),
        Bootstrap::AlreadyCompleted(email) if !at_startup => println!(
            "Development seed ready: administrator already completed, user {email} (existing; password preserved)."
        ),
        Bootstrap::AlreadyCompleted(_) => {}
        Bootstrap::Refused(subject) => {
            let message = format!(
                "Sign in as an existing administrator, or use a fresh development database, because this one has {subject} but no record of creating {email}."
            );
            if !at_startup {
                eprintln!("development seed refused: {message}");
                return Err(Error::Invalid);
            }
            println!("{message}");
        }
    }
    let users = app
        .services
        .get::<bilibi_user::UserService>("core/user.accounts")?;
    match users.settle_bootstrap_affiliation(db).await? {
        BootstrapAffiliation::Seated => {
            println!("The administrator now has a desk in the platform operator's company.")
        }
        BootstrapAffiliation::AlreadyLinked if !at_startup => {
            println!("The administrator already names a Person; its existing links are kept.")
        }
        BootstrapAffiliation::Deferred(reason) if !at_startup => {
            println!("The administrator did not receive a desk: {reason}.")
        }
        _ => {}
    }
    Ok(())
}

async fn production_runs(
    db: &mut Db,
    app: &crate::App,
) -> Result<Vec<bilibi_database::seeds::SeedRun>> {
    let modules = crate::modules()?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await
}

async fn bootstrap(
    db: &mut Db,
    app: &crate::App,
    company: Option<&str>,
    email: &str,
) -> Result<Bootstrap> {
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    // Serializes concurrent seeds; the provisioning locks the operator marker.
    tx.batch_execute("LOCK TABLE users IN SHARE ROW EXCLUSIVE MODE")
        .await?;
    // The receipt makes the bootstrap one-time: nothing below runs again, so
    // a role, password or sample the operator changed stays changed.
    if let Some(receipt) = tx
        .query_opt("SELECT admin_email FROM user_bootstrap", &[])
        .await?
    {
        return Ok(Bootstrap::AlreadyCompleted(receipt.get(0)));
    }
    if tx
        .query_opt(
            "SELECT 1 FROM platform_operator WHERE tenant_id IS NOT NULL",
            &[],
        )
        .await?
        .is_some()
    {
        return Ok(Bootstrap::Refused("a platform operator"));
    }
    if tx
        .query_opt("SELECT 1 FROM users LIMIT 1", &[])
        .await?
        .is_some()
    {
        return Ok(Bootstrap::Refused("user accounts"));
    }
    let tenant = provision(&tx, company).await?;
    let name = if company.is_some() {
        "Administrator"
    } else {
        ADMIN_NAME
    };
    let hash = bilibi_user::hash_password(DEVELOPMENT_PASSWORD)?;
    let user: i64 = tx
        .query_one(
            "SELECT nextval(pg_get_serial_sequence('users','id'))::bigint",
            &[],
        )
        .await?
        .get(0);
    let identity: i64 = tx
        .query_one(
            "INSERT INTO user_identities(kind,email,password_hash,last_tenant_id) VALUES('staff',$1,$2,$3) RETURNING id",
            &[&email, &hash, &tenant],
        )
        .await?
        .get(0);
    tx.execute(
        "INSERT INTO users(id,tenant_id,identity_id,name) VALUES($1,$2,$3,$4)",
        &[&user, &tenant, &identity, &name],
    )
    .await?;
    grants.reconcile_tenant_in(&tx, tenant).await?;
    tx.execute(
        "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT $1,$2,id FROM roles WHERE tenant_id=$1 AND code='core_admin' ON CONFLICT DO NOTHING",
        &[&tenant, &user],
    )
    .await?;
    let receipt = tx
        .execute(
            "INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id) \
             SELECT 1,t.name,c.name,c.code,$3,t.id,$2,c.id FROM tenants t \
             JOIN tenant_primary_companies p ON p.tenant_id=t.id JOIN companies c ON c.tenant_id=t.id AND c.id=p.company_id \
             WHERE t.id=$1",
            &[&tenant, &user, &email],
        )
        .await?;
    if receipt != 1 {
        eprintln!("the platform-operator tenant {tenant} has no primary company");
        return Err(Error::Invalid);
    }
    let mut who = Attribution::system(Some("dev-seed"))?;
    who.tenant = Some(tenant);
    record_action(
        &*tx,
        &who,
        None,
        "user.bootstrap.completed",
        json!({"user_id":user,"role":"core_admin"}),
        true,
    )
    .await?;
    let modules = if company.is_some() {
        0
    } else {
        bilibi_database::seeds::run_development(
            &tx,
            &crate::modules()?,
            app.services.catalog()?,
            &app.services,
        )
        .await?
    };
    tx.commit().await?;
    Ok(Bootstrap::Created { modules })
}

/// The platform-operator tenant and its primary company, through Company's
/// provisioning on the bootstrap transaction.
async fn provision(tx: &Transaction<'_>, application: Option<&str>) -> Result<i64> {
    let name = application.unwrap_or(COMPANY_NAME);
    let company = NewCompany {
        name: name.into(),
        code: Some(
            if application.is_some() {
                "main"
            } else {
                COMPANY_CODE
            }
            .into(),
        ),
        legal_name: Some(name.into()),
        ..NewCompany::default()
    };
    match primary::provision_platform_operator_in(tx, application.unwrap_or(TENANT_NAME), &company)
        .await?
    {
        ProvisionOutcome::Provisioned(result) => Ok(result.tenant.id),
        ProvisionOutcome::Refused(errors) => {
            for error in errors {
                eprintln!("{}: {}", error.field, error.message);
            }
            Err(Error::Invalid)
        }
    }
}

/// `bilibi-web seed-production`: apply the production seeds, then bring
/// the built-in roles in line with the program the operator is installing.
pub async fn production(pool: &bilibi_database_pool::Pool) -> Result<()> {
    // This command's unit of work (ADR 38).
    let mut unit = pool.open();
    let db = &mut unit;
    let app = crate::App::new(pool, "http://localhost")?;
    for run in production_runs(db, &app).await? {
        println!(
            "{} {}",
            run.version,
            if run.applied {
                "applied"
            } else {
                "already applied"
            }
        );
    }
    reconcile_roles(db, &app).await
}

pub async fn reconcile_roles(db: &mut Db, app: &crate::App) -> Result<()> {
    let (changed, skipped) = app
        .services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    for line in &skipped {
        println!("{line}");
    }
    match changed {
        0 if skipped.is_empty() => println!("Built-in roles are up to date."),
        0 => {}
        1 => println!("Updated 1 built-in role."),
        _ => println!("Updated {changed} built-in roles."),
    }
    Ok(())
}
