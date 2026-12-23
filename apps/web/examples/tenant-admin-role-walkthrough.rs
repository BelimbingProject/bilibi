//! Running proof of the contributed Tenant Admin role (`tenant_admin`): it
//! runs the tenant's desks and people without owning the tenant. It can give
//! and take a desk across the tenant's companies, read and update a staff
//! account, and find a Person to link; it cannot give Tenant Owner, edit its
//! own role, or read another tenant. Reconciliation installs it on an existing
//! installation and keeps role ids and assignments.
//!
//!     BILIBI_TENANT_ADMIN_DEMO=disposable cargo run -p bilibi-web --example tenant-admin-role-walkthrough
//!
//! Use only a disposable migrated database.
use bilibi_authz::{self as authz, grants::Grants, Reach, Vocabulary};
use bilibi_base::tenancy::Authentication;
use bilibi_database::{migrate, Error};

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}

/// The keys Tenant Admin holds, each for a stated job.
const HOLDS: &[(&str, &str)] = &[
    ("tenancy.tenant.view", "read its own tenant's details"),
    (
        "admin.user.list",
        "open the Users page to manage staff and desks",
    ),
    ("admin.user.view", "read a staff account of its tenant"),
    (
        "admin.user.update",
        "update that account and write its Person link",
    ),
    ("admin.user.desk.manage", "give or take a desk"),
    ("admin.person.list", "find the Person to link"),
    ("admin.company.view", "open a company's Access panel"),
    (
        "admin.company.tenant-wide.manage",
        "reach every company of the tenant",
    ),
];

/// Keys a Tenant Admin must not hold: owner powers, company-record edits,
/// role administration, credentials, impersonation and SSO.
const WITHHELD: &[&str] = &[
    "admin.company.update",
    "admin.authz.role.list",
    "admin.authz.role.view",
    "admin.authz.role.create",
    "admin.authz.role.update",
    "admin.authz.role.delete",
    "admin.authz.capability.list",
    "admin.user.create",
    "admin.user.delete",
    "admin.user.invite",
    "admin.user.impersonate",
    "admin.user.sso.manage",
    "admin.user.two-factor-reset",
    "tenancy.tenant.rename",
    "admin.tenancy.tenant.create",
    "admin.tenancy.tenant.setup.manage",
];

/// The stored roles and assignments of tenant 1, as comparable text.
async fn snapshot(
    checking: &mut bilibi_walkthrough_fixture::Checking,
) -> bilibi_database::Result<(String, String)> {
    let roles = checking
        .query_one(
            "SELECT COALESCE(string_agg(id||':'||code||':'||is_system, ',' ORDER BY id), '') FROM roles WHERE tenant_id = 1",
            &[],
        )
        .await?
        .get::<_, String>(0);
    let assignments = checking
        .query_one(
            "SELECT COALESCE(string_agg(user_id||':'||role_id, ',' ORDER BY user_id, role_id), '') FROM principal_roles WHERE tenant_id = 1",
            &[],
        )
        .await?
        .get::<_, String>(0);
    Ok((roles, assignments))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_TENANT_ADMIN_DEMO").as_deref() != Ok("disposable") {
        return Err("use a disposable database and set BILIBI_TENANT_ADMIN_DEMO=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let mut checking = bilibi_walkthrough_fixture::checking().await?;

    // Reconcile as a deploy does, then again as a later deploy would: Tenant
    // Admin is installed without a migration and nothing stored changes.
    grants.reconcile(db).await?;
    // A custom role and its assignment must survive reconciliation too.
    let custom: i64 = checking
        .query_one(
            "INSERT INTO roles(tenant_id,name,code,is_system,grant_all) VALUES(1,'Tenant Admin proof','tenant_admin_proof',false,false) RETURNING id",
            &[],
        )
        .await?
        .get(0);
    checking
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,2,$1)",
            &[&custom],
        )
        .await?;
    let (roles_before, assigned_before) = snapshot(&mut checking).await?;
    grants.reconcile(db).await?;
    let (roles_after, assigned_after) = snapshot(&mut checking).await?;
    require(
        roles_before == roles_after,
        format!("reconciliation changed an existing role: {roles_before} -> {roles_after}"),
    )?;
    require(
        assigned_before == assigned_after,
        format!(
            "reconciliation changed an existing assignment: {assigned_before} -> {assigned_after}"
        ),
    )?;
    let kept: bool = checking
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM principal_roles WHERE tenant_id=1 AND user_id=2 AND role_id=$1)
             AND EXISTS(SELECT 1 FROM roles WHERE tenant_id=1 AND id=$1 AND code='tenant_admin_proof')",
            &[&custom],
        )
        .await?
        .get(0);
    require(
        kept,
        "reconciliation did not keep the custom role and its assignment",
    )?;
    println!(
        "== Reconciliation installed Tenant Admin and kept role ids, custom roles and assignments"
    );

    // The role exists once per tenant and is a system role.
    let role: i64 = checking
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='tenant_admin' AND is_system",
            &[],
        )
        .await?
        .get(0);
    let other_role: i64 = checking
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=2 AND code='tenant_admin' AND is_system",
            &[],
        )
        .await?
        .get(0);
    let owner_role: i64 = checking
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='tenant_owner' AND is_system",
            &[],
        )
        .await?
        .get(0);
    require(
        role != other_role,
        "each tenant must keep its own role instance",
    )?;

    // Give the Tenant Admin role to Sam Staff (3) alone, as an administrator
    // would, so the proofs below see only that role's capabilities.
    checking
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=3",
            &[],
        )
        .await?;
    checking
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,3,$1)",
            &[&role],
        )
        .await?;

    let scope = {
        let client = db.get().await?;
        auth.authenticate(&**client, 1, 3, String::new()).await?
    };

    println!("== Tenant Admin holds what running desks and people needs");
    for (key, job) in HOLDS {
        let decision = authz::decide(&**checking, &scope, key).await?;
        require(
            decision.allowed,
            format!("{key} ({job}) was refused: {}", decision.reason),
        )?;
        println!("  allow {key}: {job}");
    }
    println!("== Tenant Admin does not hold owner, role, credential or SSO powers");
    for key in WITHHELD {
        let decision = authz::decide(&**checking, &scope, key).await?;
        require(!decision.allowed, format!("{key} was allowed"))?;
        println!("  deny  {key} ({})", decision.reason);
    }

    println!("== It manages desks across the tenant's companies");
    app.user.set_desk(db, &scope, 2, 1, true).await?;
    let assigned: bool = checking
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=1 AND person_id=1 AND company_id=2)",
            &[],
        )
        .await?
        .get(0);
    require(assigned, "the desk was not written")?;
    app.user.set_desk(db, &scope, 2, 1, false).await?;
    let removed: bool = checking
        .query_one(
            "SELECT NOT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=1 AND person_id=1 AND company_id=2)",
            &[],
        )
        .await?
        .get(0);
    require(removed, "the desk was not removed")?;
    println!("  gave and took a desk in company 2");

    println!("== It cannot edit a company record it reaches");
    let version: i64 = checking
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=2",
            &[],
        )
        .await?
        .get(0);
    match app
        .company
        .save_as(
            db,
            &scope,
            &bilibi_company::Edit {
                id: 2,
                field: "name".into(),
                value: "Renamed by Tenant Admin".into(),
                version,
            },
        )
        .await
    {
        Err(Error::Forbidden) => println!("  refused: Forbidden"),
        other => return Err(format!("editing a company record was {other:?}").into()),
    }

    println!("== It cannot give Tenant Owner");
    match grants.assign_role(db, &scope, 3, owner_role, true).await {
        Err(Error::Forbidden) => println!("  refused: Forbidden"),
        other => return Err(format!("giving Tenant Owner was {other:?}").into()),
    }

    println!("== It cannot edit its own role");
    match grants
        .set_role_capability(db, &scope, role, "admin.user.delete", Some(Reach::All))
        .await
    {
        Err(Error::Forbidden) => println!("  refused: Forbidden"),
        other => return Err(format!("editing its own role was {other:?}").into()),
    }
    match grants.assign_role(db, &scope, 3, role, false).await {
        Err(Error::Forbidden) => println!("  refused: Forbidden"),
        other => return Err(format!("removing its own role was {other:?}").into()),
    }

    println!("== It cannot change a Tenant Owner's account, but can change a staff account");
    checking
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,2,$1) ON CONFLICT DO NOTHING",
            &[&owner_role],
        )
        .await?;
    let staff: i64 = checking
        .query_one(
            "SELECT id FROM users WHERE tenant_id=1 AND id NOT IN (2,3) ORDER BY id LIMIT 1",
            &[],
        )
        .await?
        .get(0);
    let staff_role: i64 = checking
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='staff' AND is_system",
            &[],
        )
        .await?
        .get(0);
    checking
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=$1",
            &[&staff],
        )
        .await?;
    checking
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,$2)",
            &[&staff, &staff_role],
        )
        .await?;
    let owner_account = app.user.account(db, &scope, 2).await?;
    match app
        .user
        .update_account(
            db,
            &scope,
            2,
            owner_account.version,
            bilibi_user::AccountField::Name,
            "Renamed Owner",
        )
        .await
    {
        Err(bilibi_user::AccountError::Outranked) => println!("  refused: renaming an owner"),
        other => return Err(format!("renaming a Tenant Owner was {other:?}").into()),
    }
    if app.user.unlink(db, &scope, 2).await.is_ok() {
        return Err("unlinking a Tenant Owner's Person was allowed".into());
    }
    println!("  refused: unlinking an owner's Person");
    let staff_account = app.user.account(db, &scope, staff).await?;
    app.user
        .update_account(
            db,
            &scope,
            staff,
            staff_account.version,
            bilibi_user::AccountField::Name,
            "Renamed Staff",
        )
        .await?;
    println!("  renamed staff account {staff}");
    app.user.unlink(db, &scope, staff).await?;
    println!("  unlinked the Person of staff account {staff}");

    println!("== It cannot read another tenant");
    match app.user.account(db, &scope, 5).await {
        Err(Error::Forbidden | Error::NotFound) => println!("  refused: another tenant's account"),
        Ok(account) => return Err(format!("read another tenant's account: {account:?}").into()),
        Err(error) => return Err(format!("another tenant's account was {error:?}").into()),
    }
    match app.user.set_desk(db, &scope, 100, 1, true).await {
        Err(Error::Forbidden | Error::NotFound) => println!("  refused: another tenant's company"),
        other => return Err(format!("a desk in another tenant was {other:?}").into()),
    }

    // The proof did not widen the role: the vocabulary still lists exactly
    // the keys above.
    let vocabulary = Vocabulary::from_inventory()?;
    let held: Vec<&str> = vocabulary.roles["tenant_admin"]
        .capabilities
        .iter()
        .copied()
        .collect();
    for (key, _) in HOLDS {
        require(
            held.contains(key),
            format!("{key} is missing from the role"),
        )?;
    }
    for key in WITHHELD {
        require(!held.contains(key), format!("{key} is in the role"))?;
    }
    println!(
        "PASS: Tenant Admin runs desks and people, and cannot own the tenant, edit its own role, or read another tenant"
    );
    Ok(())
}
