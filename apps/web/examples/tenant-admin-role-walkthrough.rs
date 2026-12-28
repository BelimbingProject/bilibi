//! Running proof of the contributed Tenant Admin role (`tenant_admin`): it
//! runs the tenant's desks and people without owning the tenant. It can give
//! and take a desk across the tenant's companies, read and update a staff
//! account, and find a Person to link; it cannot give Tenant Owner, edit its
//! own role, or read another tenant. Reconciliation installs it on an existing
//! installation and keeps role ids and assignments.
//!
//!     BILIBI_TENANT_ADMIN_DEMO=disposable cargo run -p bilibi-web --example tenant-admin-role-walkthrough
//!
//! Use a disposable database and set BILIBI_MAIL_DIR to an empty directory.
//! Leave MAIL_HOST unset so recovery reaches only the development mailbox.
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_authz::{
    self as authz,
    grants::{Direct, Grants},
    Reach, Vocabulary,
};
use bilibi_base::tenancy::Authentication;
use bilibi_database::{migrate, Db, Error};
use bilibi_tenancy::Scope;
use bilibi_user::{AccountError, AccountField, LinkError};
use serde_json::json;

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
    if std::env::var_os("MAIL_HOST").is_some() {
        return Err("unset MAIL_HOST to use the development mailbox".into());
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
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=1 AND user_id=1 AND company_id=2)",
            &[],
        )
        .await?
        .get(0);
    require(assigned, "the desk was not written")?;
    app.user.set_desk(db, &scope, 2, 1, false).await?;
    let removed: bool = checking
        .query_one(
            "SELECT NOT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=1 AND user_id=1 AND company_id=2)",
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
    // The fixture's manager has a linked Person with a different email.
    let staff = 1_i64;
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
    let core_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let core = app.security.guard(db, &core_login.token).await?;
    grants
        .assign_role(db, &core, staff, staff_role, true)
        .await?;
    require(
        authz::has_effective_role(&**checking, &core, staff_role, staff).await?,
        "Core Administrator did not assign Staff",
    )?;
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

    job_accounts(db, &app, &core, staff, custom).await?;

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

async fn rename(
    db: &mut Db,
    app: &bilibi_web::App,
    actor: &Scope,
    user: i64,
    name: &str,
) -> std::result::Result<bilibi_user::Account, AccountError> {
    let account = app.user.account(db, actor, user).await?;
    app.user
        .update_account(db, actor, user, account.version, AccountField::Name, name)
        .await
}

async fn protected(
    db: &mut Db,
    app: &bilibi_web::App,
    recovery: &Call<'_>,
    user: i64,
    job: &str,
) -> Result<()> {
    let actor = recovery.scope;
    let before = app.user.account(db, actor, user).await?;
    require(
        matches!(
            rename(db, app, actor, user, "Wrong name").await,
            Err(AccountError::Outranked)
        ),
        format!("a user manager without {job} could rename its holder"),
    )?;
    require(
        matches!(app.user.unlink(db, actor, user).await,
            Err(LinkError::Access(Error::Refused(reason))) if reason == AccountError::Outranked.to_string()),
        format!("a user manager without {job} could change the holder's Person"),
    )?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    require(
        matches!(pages.submit(db, recovery, json!({"user_id": user})).await,
            Err(bilibi_agent_api::Error::Backend(Error::Refused(reason))) if reason == AccountError::Outranked.to_string()),
        format!("a user manager without {job} could request recovery for its holder"),
    )?;
    require(
        app.user.account(db, actor, user).await?.version == before.version,
        "refused edits changed the account",
    )?;
    println!("  account edits and recovery stayed protected for {job}");
    Ok(())
}

async fn job_accounts(
    db: &mut Db,
    app: &bilibi_web::App,
    core: &Scope,
    staff: i64,
    custom: i64,
) -> Result<()> {
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let checking = bilibi_walkthrough_fixture::checking().await?;
    let roles: std::collections::BTreeMap<String, i64> = checking
        .query(
            "SELECT code,id FROM roles WHERE tenant_id=1 AND is_system AND code IS NOT NULL",
            &[],
        )
        .await?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let admin_login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let recovery = Call {
        service: "core/user.pages",
        event: "send_recovery",
        contract: "core.user.recovery.send",
        scope: &admin,
        credential: &admin_login.token,
    };
    require(
        authz::has_effective_role(&**checking, core, roles["core_admin"], core.user()).await?,
        "expected Core Administrator",
    )?;
    // Give the second account manager User Editor alone.
    grants
        .assign_role(db, core, 7, roles["clerk"], false)
        .await?;
    grants
        .assign_role(db, core, 7, roles["user_editor"], true)
        .await?;
    let editor_login = app
        .user
        .login(
            db,
            "contractor@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let editor = app.security.guard(db, &editor_login.token).await?;
    for actor in [&admin, &editor] {
        require(
            matches!(
                grants
                    .assign_role(db, actor, staff, roles["sales"], true)
                    .await,
                Err(Error::Forbidden)
            ),
            "account maintenance must not give role assignment",
        )?;
    }
    grants
        .assign_role(db, core, staff, roles["sales"], true)
        .await?;
    require(
        authz::has_effective_role(&**checking, core, roles["sales"], staff).await?,
        "Core Administrator did not assign Sales",
    )?;
    require(
        !authz::holds_everything_of(&**checking, &admin, staff).await?,
        "Tenant Admin unexpectedly covers Sales for impersonation",
    )?;
    require(
        matches!(
            app.user.remove_membership(db, &editor, staff).await,
            Err(AccountError::Outranked)
        ),
        "User Editor could remove a membership with unmatched Sales rights",
    )?;

    // The Person has a different email. Recovery must still reach only the verified sign-in.
    checking.execute("UPDATE user_identities SET email_verified_at=now() WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=$1)", &[&staff]).await?;
    let sales = rename(db, app, core, staff, "Ada Sales").await?;
    require(
        sales.name == "Ada Sales",
        "Core Administrator could not manage Sales",
    )?;
    let updated = rename(db, app, &editor, staff, "  Ada  Sales  ").await?;
    require(
        updated.name == "Ada  Sales",
        "User Editor did not rename the Sales account",
    )?;
    pages
        .submit(
            db,
            &Call {
                event: "save_field",
                contract: "core.user.account.update",
                ..recovery
            },
            json!({"user_id":staff,"version":updated.version,"name":"Ada O'Neil"}),
        )
        .await?;
    let person = bilibi_person::PersonId::new(1)?;
    app.user.link_person(db, &admin, staff, person).await?;
    let linked = app.user.account(db, &admin, staff).await?;
    require(
        linked.name == "Ada O'Neil"
            && linked.links.person == Some(person)
            && linked.email == "manager@example.test",
        "Tenant Admin edits did not preserve the account's sign-in",
    )?;
    let mailbox = bilibi_mail::Mailbox::new(std::env::var("BILIBI_MAIL_DIR")?.into(), 100);
    let before = mailbox.entries()?.len();
    let editor_recovery = Call {
        scope: &editor,
        credential: &editor_login.token,
        ..recovery
    };
    for (index, call) in [&recovery, &editor_recovery].into_iter().enumerate() {
        pages.submit(db, call, json!({"user_id":staff})).await?;
        for _ in 0..50 {
            if mailbox.entries()?.len() > before + index {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let mail = mailbox.entries()?;
        require(
            mail.len() == before + index + 1,
            "expected one message per recovery request",
        )?;
        let wire = mailbox.read(&mail[0].id)?;
        let message = bilibi_mail::parse(wire.as_bytes(), &bilibi_mail::ParseLimits::default())?;
        require(
            message.to.len() == 1
                && message.to[0].email == linked.email
                && message.subject.as_deref() == Some("Recover your sign-in"),
            "the recovery message went to the wrong mailbox",
        )?;
        // The second request is subject to the normal one-minute throttle.
        if index == 0 {
            require(
                message
                    .text
                    .as_deref()
                    .is_some_and(|body| body.contains("/reset-password/")),
                "the verified sign-in did not receive the recovery link",
            )?;
        }
    }
    // User Editor can change the link too, but choosing a contact still
    // requires the directory read that Tenant Admin already holds.
    app.user.unlink(db, &editor, staff).await?;
    require(
        matches!(
            app.user.link_person(db, &editor, staff, person).await,
            Err(LinkError::Access(Error::Forbidden))
        ),
        "User Editor looked up a contact without directory access",
    )?;
    grants
        .set_direct(
            db,
            core,
            editor.user(),
            bilibi_person::LIST,
            Some(Direct::Allow(Reach::All)),
        )
        .await?;
    let relinked = app.user.link_person(db, &editor, staff, person).await?;
    require(
        relinked.person == Some(person),
        "User Editor could not link an available Person",
    )?;
    println!("  Tenant Admin and User Editor managed Sales, recovery reached the verified sign-in");

    // The same key via a direct grant or a custom copy is still protected.
    grants
        .set_direct(
            db,
            core,
            staff,
            "products.view",
            Some(Direct::Allow(Reach::All)),
        )
        .await?;
    protected(db, app, &recovery, staff, "a direct grant alongside Sales").await?;
    grants
        .set_direct(db, core, staff, "products.view", None)
        .await?;
    grants
        .assign_role(db, core, staff, roles["hr"], true)
        .await?;
    protected(db, app, &recovery, staff, "Sales and HR").await?;
    grants
        .assign_role(db, core, staff, roles["sales"], false)
        .await?;
    protected(db, app, &recovery, staff, "HR").await?;
    require(
        matches!(
            rename(db, app, &editor, staff, "Wrong name").await,
            Err(AccountError::Outranked)
        ),
        "User Editor could rename an HR account",
    )?;
    let hr = rename(db, app, core, staff, "Ada HR").await?;
    require(
        hr.name == "Ada HR",
        "Core Administrator could not manage HR",
    )?;
    grants
        .assign_role(db, core, staff, roles["hr"], false)
        .await?;
    grants
        .set_role_capability(db, core, custom, "products.view", Some(Reach::All))
        .await?;
    grants.assign_role(db, core, staff, custom, true).await?;
    protected(
        db,
        app,
        &recovery,
        staff,
        "a custom role with a Sales permission",
    )
    .await?;
    require(
        mailbox.entries()?.len() == before + 2,
        "a protected account received unexpected mail",
    )?;
    grants.assign_role(db, core, staff, custom, false).await?;
    grants
        .assign_role(db, core, staff, roles["supply_chain"], true)
        .await?;
    app.user.unlink(db, &admin, staff).await?;
    require(
        app.user
            .account(db, &admin, staff)
            .await?
            .links
            .person
            .is_none(),
        "Tenant Admin could not unlink the Person from Supply chain",
    )?;
    println!("  Core Administrator assigned Staff and job roles and managed Sales and HR");
    Ok(())
}
