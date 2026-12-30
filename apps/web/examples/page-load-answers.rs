//! Running-database proof that a page load asks each access question once
//! (Base Authz README, "One page load asks once"): every verdict is the one the
//! database gives, for each account, an impersonation, another tenant and each
//! company, with all of them asking in the same load; a permission removed
//! while a page loads counts from the next load; a write inside a load asks
//! again in its transaction; and a decision, allowed or denied, is logged once
//! in a load, and every time outside one. What a page shows (`ProvenViewer`) is
//! what each capability, operator and owner check says on its own. Explicit disposable DB with the walkthrough fixture
//! only; exits non-zero when a check does not hold.
//!
//! BILIBI_PAGE_LOAD_ANSWERS=disposable cargo run -p bilibi-web --example page-load-answers
use bilibi_authz::grants::{Direct, Grants};
use bilibi_database::{page_load, Db, Error, MutationBoundary};
use bilibi_tenancy::Scope;
use std::sync::Arc;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const KEY: &str = bilibi_company::VIEW;
const VIEWER: i64 = 2;

type Failure = Box<dyn std::error::Error>;

fn prove(label: &str, passed: bool) -> Result<(), Failure> {
    if !passed {
        return Err(format!("FAIL: {label}").into());
    }
    println!("PASS: {label}");
    Ok(())
}

/// Every verdict on `scope`, by question. A refusal is a verdict too.
async fn verdicts(db: &Db, scope: &Scope) -> Result<Vec<String>, Failure> {
    let client = &**db.get().await?;
    let mut found = Vec::new();
    for key in bilibi_authz::vocabulary()?.capabilities.keys() {
        let holds = bilibi_authz::holds(client, scope, key).await;
        let decided = bilibi_authz::decide(client, scope, key).await;
        let reach = bilibi_authz::reach_proof(client, scope, key).await;
        found.push(format!("{key}: {holds:?} {decided:?} {reach:?}"));
    }
    for company in [None, Some(1), Some(2)] {
        let held =
            bilibi_authz::effective_capabilities_in_company(client, scope, scope.user(), company)
                .await;
        found.push(format!("holds in {company:?}: {held:?}"));
    }
    // 2 is no desk of anyone here, 100 is another tenant's, 9999 is nobody's.
    for company in [1, 2, 100, 9999] {
        for key in [KEY, bilibi_company::UPDATE] {
            let decided = bilibi_authz::decide_company_proof(client, scope, key, Some(company));
            let decided = decided.await;
            let target = bilibi_company::authorize_work_target(client, scope, company, key).await;
            found.push(format!("{key} in {company}: {decided:?} {target:?}"));
        }
    }
    let companies = bilibi_company::work_companies(client, scope, &[KEY]).await;
    let companies = companies.map(|all| all.iter().map(|one| one.id.get()).collect::<Vec<_>>());
    let restricted = bilibi_authz::fields::restricted(client, scope).await;
    let restricted = restricted.map(|tables| {
        let sorted = |fields: std::collections::HashSet<String>| {
            fields
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
        };
        tables
            .into_iter()
            .map(|(table, fields)| (table, sorted(fields)))
            .collect::<Vec<_>>()
    });
    found.push(format!("works in {companies:?}, withheld {restricted:?}"));
    Ok(found)
}

/// What a page may show each account is what every check says on its own.
async fn shown(
    db: &Db,
    scopes: &[(&str, Scope)],
    stage: &str,
    operators: &[&str],
    owners: &[&str],
) -> Result<(), Failure> {
    use bilibi_authz::ProvenViewer;
    use bilibi_module_registry::contributions::Access;
    let client = &**db.get().await?;
    let proven = |error: Option<Error>| match error {
        None => Ok(true),
        Some(Error::Forbidden) => Ok(false),
        Some(error) => Err(error),
    };
    let mut standings = Vec::new();
    for (account, scope) in scopes {
        let viewer = ProvenViewer::prove(client, scope).await?;
        let operator = proven(bilibi_tenancy::prove_operator(client, scope).await.err())?;
        let owner = proven(bilibi_tenancy::prove_owner(client, scope).await.err())?;
        let (mut seen, mut hidden) = (0, 0);
        for key in bilibi_authz::vocabulary()?.capabilities.keys() {
            let holds = bilibi_authz::holds(client, scope, key).await?;
            if viewer.admits(Access::Capability(key)) != holds
                || viewer.admits(Access::OperatorCapability(key)) != (operator && holds)
            {
                return Err(format!("FAIL: {stage}, {account}: {key} shows wrongly").into());
            }
            *if holds { &mut seen } else { &mut hidden } += 1;
        }
        prove(
            &format!("{stage}, {account}: {seen} capabilities show and {hidden} do not"),
            seen > 0
                && hidden > 0
                && viewer.admits(Access::SignedIn)
                && viewer.admits(Access::Operator) == operator
                && viewer.admits(Access::Owner) == owner,
        )?;
        for kind in ["core/company", "core/person", "core/product"] {
            let panels = bilibi_authz::record_panels(kind, "panel")?;
            let admitted = bilibi_authz::admitted_panels(client, scope, &panels).await?;
            let admitted: Vec<_> = admitted.into_iter().map(|panel| panel.embed).collect();
            let expected: Vec<_> = panels
                .iter()
                .filter(|panel| viewer.admits(panel.access))
                .map(|panel| panel.embed)
                .collect();
            if admitted != expected {
                return Err(format!("FAIL: {stage}, {account}: panels of {kind}").into());
            }
        }
        standings.push((*account, operator, owner));
    }
    let named = |test: fn(&(&str, bool, bool)) -> bool| -> Vec<&str> {
        standings
            .iter()
            .filter(|one| test(one))
            .map(|one| one.0)
            .collect()
    };
    prove(
        &format!("{stage}: operator {operators:?}, owner {owners:?}"),
        named(|one| one.1) == operators && named(|one| one.2) == owners,
    )
}

struct Proof<'a> {
    /// The page's own unit of work.
    db: Db,
    /// Opens another request's.
    pool: bilibi_database_pool::Pool,
    grants: Arc<Grants>,
    admin: &'a Scope,
    viewer: &'a Scope,
}
impl Proof<'_> {
    /// An administrator changes the viewer's access in a request of their own,
    /// which is a task of its own, as the web host runs it.
    async fn rule(&self, rule: Option<Direct>) -> Result<(), Failure> {
        let mut unit = self.pool.open();
        let (grants, admin) = (self.grants.clone(), self.admin.clone());
        let change = async move {
            grants
                .set_direct(&mut unit, &admin, VIEWER, KEY, rule)
                .await
        };
        Ok(tokio::spawn(change).await??)
    }
    async fn holds(&self) -> Result<bool, Failure> {
        let client = self.db.get().await?;
        Ok(bilibi_authz::holds(&**client, self.viewer, KEY).await?)
    }
    async fn decide(&self, times: usize) -> Result<(), Failure> {
        for _ in 0..times {
            let client = self.db.get().await?;
            bilibi_authz::decide(&**client, self.viewer, KEY).await?;
        }
        Ok(())
    }
    async fn logged(&self, allowed: bool) -> Result<i64, Failure> {
        let client = self.db.get().await?;
        let row = client
            .query_one(
                "SELECT count(*) FROM authz_decision_log WHERE tenant_id=1 AND user_id=$1 AND capability=$2 AND allowed=$3",
                &[&VIEWER, &KEY, &allowed],
            )
            .await?;
        Ok(row.get(0))
    }

    async fn revoked_while_loading(&mut self) -> Result<(), Failure> {
        prove("the viewer holds the capability", self.holds().await?)?;
        page_load::during(true, async {
            prove("a page load asks", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            prove(
                "a permission removed while the page loads still answers this load",
                self.holds().await?,
            )
        })
        .await?;
        prove("it is gone outside a load", !self.holds().await?)?;
        let next = page_load::during(true, self.holds()).await?;
        prove("it is gone in the next load", !next)?;
        self.rule(None).await?;
        let next = page_load::during(true, self.holds()).await?;
        prove("given back, it answers the next load", next)
    }

    async fn write_asks_again(&mut self, boundary: &MutationBoundary) -> Result<(), Failure> {
        page_load::during(true, async {
            prove("a page load asks before a write", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            let context = self.viewer.mutation_context("walkthrough.page-load");
            let client = self.db.get_mut().await?;
            let tx = boundary.begin(client, context).await?;
            let refused = bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await;
            prove(
                "a write in the same load asks again in its transaction and is refused",
                matches!(refused, Err(Error::Forbidden)),
            )?;
            tx.rollback().await?;
            prove(
                "after the write the load asks again too",
                !self.holds().await?,
            )
        })
        .await?;
        self.rule(None).await?;

        page_load::during(true, async {
            prove("a page load asks before a plain write", self.holds().await?)?;
            self.rule(Some(Direct::Deny)).await?;
            let tx = self.db.get_mut().await?.transaction().await?;
            let holds = bilibi_authz::holds(&*tx, self.viewer, KEY).await?;
            tx.rollback().await?;
            prove("a transaction that may write asks again", !holds)
        })
        .await?;
        self.rule(None).await?;
        Ok(())
    }

    async fn logs(&mut self, boundary: &MutationBoundary) -> Result<(), Failure> {
        let before = self.logged(true).await?;
        self.decide(3).await?;
        prove(
            "outside a load every decision is logged",
            self.logged(true).await? == before + 3,
        )?;

        let before = self.logged(true).await?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "a load logs one decision once",
            self.logged(true).await? == before + 1,
        )?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "the next load logs it again",
            self.logged(true).await? == before + 2,
        )?;

        let before = self.logged(true).await?;
        page_load::during(true, async {
            self.decide(1).await?;
            let context = self.viewer.mutation_context("walkthrough.page-load");
            let client = self.db.get_mut().await?;
            let tx = boundary.begin(client, context).await?;
            bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await?;
            bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await?;
            tx.commit().await?;
            Ok::<_, Failure>(())
        })
        .await?;
        prove(
            "a write in a load logs each of its checks",
            self.logged(true).await? == before + 3,
        )?;

        let before = self.logged(true).await?;
        page_load::during(true, async {
            let tx = self.db.get_mut_to_read().await?.transaction().await?;
            bilibi_authz::decide(&*tx, self.viewer, KEY).await?;
            tx.rollback().await?;
            self.decide(2).await
        })
        .await?;
        prove(
            "a decision whose log row was rolled back is logged again",
            self.logged(true).await? == before + 1,
        )
    }
    async fn denials(&mut self, boundary: &MutationBoundary) -> Result<(), Failure> {
        self.rule(Some(Direct::Deny)).await?;
        let before = self.logged(false).await?;
        self.decide(3).await?;
        prove(
            "outside a load every denial is logged",
            self.logged(false).await? == before + 3,
        )?;

        let before = self.logged(false).await?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "a load logs one denial once",
            self.logged(false).await? == before + 1,
        )?;
        page_load::during(true, self.decide(3)).await?;
        prove(
            "the next load logs the denial again",
            self.logged(false).await? == before + 2,
        )?;

        let before = self.logged(false).await?;
        page_load::during(true, async {
            self.decide(1).await?;
            let context = self.viewer.mutation_context("walkthrough.page-load");
            let client = self.db.get_mut().await?;
            let tx = boundary.begin(client, context).await?;
            for _ in 0..2 {
                let refused = bilibi_authz::authorize_key(tx.sql(), self.viewer, KEY).await;
                prove(
                    "a write in a load is refused",
                    matches!(refused, Err(Error::Forbidden)),
                )?;
            }
            tx.commit().await?;
            Ok::<_, Failure>(())
        })
        .await?;
        prove(
            "a write in a load logs each of its denials",
            self.logged(false).await? == before + 3,
        )?;
        self.rule(None).await
    }
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_PAGE_LOAD_ANSWERS").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_PAGE_LOAD_ANSWERS=disposable on a freshly migrated disposable DB".into(),
        );
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    // The viewer, the clerk and the administrator each have a desk in company 1.
    db.get().await?.batch_execute(
        "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human'),(10,1,'sam_staff','Sam Staff','human'),(11,1,'lee_viewer','Lee Viewer','human') ON CONFLICT DO NOTHING; \
         UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; UPDATE users SET person_id=10 WHERE tenant_id=1 AND id=3; UPDATE users SET person_id=11 WHERE tenant_id=1 AND id=2; \
         INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,3,1),(1,2,1) ON CONFLICT DO NOTHING; \
         SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));",
    ).await?;
    let app = bilibi_web::App::new(&pool, "http://127.0.0.1:43237")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    grants.reconcile(&mut db).await?;
    // Every way to hold a key: the clerk has a role through a group, one key of
    // it denied and another allowed directly at a narrower reach; the manager
    // has a role bound to company 1 and another bound to a second company.
    db.get().await?.batch_execute(
        "INSERT INTO authz_groups(tenant_id,source,group_id,label,company_id) VALUES(1,'walkthrough',1,'Night shift',NULL); \
         INSERT INTO authz_group_roles(tenant_id,source,group_id,role_id) SELECT 1,'walkthrough',1,id FROM roles WHERE tenant_id=1 AND code='hr'; \
         INSERT INTO authz_group_members(tenant_id,source,group_id,user_id) VALUES(1,'walkthrough',1,3); \
         INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) \
             SELECT 1,3,k.capability,k.nth>1,CASE k.nth WHEN 2 THEN 'own' WHEN 3 THEN 'team' ELSE 'all' END \
             FROM (SELECT c.capability,row_number() OVER (ORDER BY c.capability) AS nth FROM role_capabilities c JOIN roles r ON r.id=c.role_id AND r.tenant_id=c.tenant_id WHERE r.tenant_id=1 AND r.code='hr') k WHERE k.nth<=3 \
             ON CONFLICT DO NOTHING; \
         INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) SELECT 1,1,id,CASE code WHEN 'sales' THEN 1 ELSE 2 END FROM roles WHERE tenant_id=1 AND code IN ('sales','user_viewer');",
    ).await?;

    let mut scopes = Vec::new();
    for account in ["admin", "manager", "viewer", "staff", "manager@other"] {
        let email = match account.split_once('@') {
            Some((name, site)) => format!("{name}@{site}.example.test"),
            None => format!("{account}@example.test"),
        };
        let login = app
            .user
            .login(&mut db, &email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        scopes.push((account, app.security.guard(&db, &login.token).await?));
    }
    // The administrator again, in another browser, looking as the viewer.
    let login = app
        .user
        .login(
            &mut db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let browser = app.security.guard(&db, &login.token).await?;
    let request = bilibi_base::audit::RequestInfo::default();
    app.user
        .impersonate(&mut db, &login.token, &browser.csrf, VIEWER, &request)
        .await
        .map_err(|refusal| format!("impersonate: {refusal:?}"))?;
    let viewed = app.security.guard(&db, &login.token).await?;
    prove("the scope is impersonated", viewed.impersonator().is_some())?;
    scopes.push(("admin as viewer", viewed));

    let mut asked = Vec::new();
    for (_, scope) in &scopes {
        asked.push(verdicts(&db, scope).await?);
    }
    prove(
        "the accounts' verdicts differ, so a mixed-up answer would show",
        asked[0] != asked[1] && asked[1] != asked[2] && asked[2] != asked[4],
    )?;
    // Everyone in one load, twice: each answer is asked for, then remembered.
    page_load::during(true, async {
        for round in ["asked", "remembered"] {
            for ((account, scope), expected) in scopes.iter().zip(&asked) {
                let found = verdicts(&db, scope).await?;
                for (found, expected) in found.iter().zip(expected) {
                    if found != expected {
                        return Err(
                            format!("FAIL: {account}, {round}: {found}, not {expected}").into()
                        );
                    }
                }
                prove(
                    &format!("{account}: {} verdicts match, {round}", expected.len()),
                    found.len() == expected.len(),
                )?;
            }
        }
        Ok::<_, Failure>(())
    })
    .await?;

    let operators = ["admin", "manager", "viewer", "staff", "admin as viewer"];
    shown(&db, &scopes, "operator tenant", &operators, &[]).await?;
    db.get().await?.batch_execute(
        "INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id) VALUES(1,'Tenant','Company','COMPANY','admin@example.test',1,4,1);",
    ).await?;
    shown(&db, &scopes, "with an owner", &operators, &["admin"]).await?;
    db.get()
        .await?
        .batch_execute("DELETE FROM platform_operator;")
        .await?;
    shown(&db, &scopes, "customer tenant", &[], &[]).await?;
    db.get()
        .await?
        .batch_execute(
            "DELETE FROM user_bootstrap; INSERT INTO platform_operator(tenant_id) VALUES(1);",
        )
        .await?;

    let mut proof = Proof {
        db,
        pool: pool.clone(),
        grants: grants.clone(),
        admin: &scopes[0].1,
        viewer: &scopes[2].1,
    };
    proof.revoked_while_loading().await?;
    proof.write_asks_again(&boundary).await?;
    proof.logs(&boundary).await?;
    proof.denials(&boundary).await?;
    println!("page load answers: all checks hold");
    Ok(())
}
