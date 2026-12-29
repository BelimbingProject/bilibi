//! Disposable running proof for company/date-qualified Authz assignments.
//! Migrate and seed-production first, with BILIBI_ENV=development. Then run
//! BILIBI_ASSIGNMENT_PROOF=disposable cargo run -p bilibi-web --example role-assignment-bounds.
//! No product records or credentials are emitted. Finance supplies the source,
//! report, artifact and HTTP MCP proof of the same company authorization path.
use bilibi_authz::{
    self as authz,
    grants::{Assignment, Grants},
    CapabilityDefinition as C, EngagementRole, RoleDefinition, SystemPrincipalDefinition,
    VocabularyContribution, ENGAGEMENT_ROLES, VOCABULARY,
};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::{Authentication, Scope};
use std::sync::Arc;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
const VIEW: &str = "reference.engagement.view";
const GLOBAL: &str = "reference.unscoped.view";
inventory::submit! { Contribution::new(VOCABULARY,"assignment-bounds.proof",Provenance {module:"base/authz",source:file!(),line:line!()}, &VocabularyContribution {
    domains:&["reference"],verbs:&["view"],capabilities:&[C::company(VIEW),C::tenant(GLOBAL)],
    roles:&[
        RoleDefinition {code:"engagement_reader",name:"Engagement reader",description:"Disposable proof",grant_all:false,capabilities:&[VIEW]},
        RoleDefinition {code:"unscoped_reader",name:"Unscoped reader",description:"Disposable proof",grant_all:false,capabilities:&[GLOBAL]},
        RoleDefinition {code:"context_reader",name:"Company-context reader",description:"Disposable proof",grant_all:false,capabilities:&[VIEW]},
    ],system_principals:&[SystemPrincipalDefinition {name:"reference-engagement-reader",capabilities:&[VIEW]}],
}) }
inventory::submit! { Contribution::new(ENGAGEMENT_ROLES,"assignment-bounds.engagement",Provenance {module:"base/authz",source:file!(),line:line!()}, &EngagementRole {role:"engagement_reader"}) }

// A registered example read uses the same owner company proof as a Domain.
struct CompanyRead;
impl bilibi_agent_api::ReadHandler for CompanyRead {
    fn owner(&self) -> &'static str {
        "base/authz_agent"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn bilibi_agent_api::OperationClient,
        scope: &'a Scope,
        input: &'a serde_json::Value,
    ) -> bilibi_agent_api::OperationFuture<'a> {
        Box::pin(async move {
            let company = input["company_id"].as_i64().ok_or(Error::Invalid)?;
            bilibi_company::authorize_work_target(client, scope, company, VIEW).await?;
            Ok(serde_json::json!({"company_id":company}).into())
        })
    }
}
fn company_input() -> serde_json::Value {
    serde_json::json!({"type":"object","required":["company_id"],"properties":{"company_id":{"type":"integer","minimum":1}}})
}
fn company_output() -> serde_json::Value {
    serde_json::json!({"type":"object"})
}
const COMPANY_READ: &str = "base.authz_agent.company_scope_proof.get";
inventory::submit! { Contribution::new(bilibi_agent_api::DEFINITIONS,"assignment-bounds.company-read",Provenance {module:"base/authz_agent",source:file!(),line:line!()}, &bilibi_agent_api::Definitions {
    operations:&[bilibi_agent_api::Operation {key:COMPANY_READ,title:"Read a company-scoped proof record",summary:"Disposable owner company proof",keywords:&[],capability:VIEW,input:company_input,output:company_output,handler:bilibi_agent_api::Handler::Read(&CompanyRead),channels:bilibi_agent_api::Channels::Every,step_up:&[]}],guides:&[],
}) }

// A preview-only write on the same capability: Plans decides it against the
// operation's company, as the read path does. Nothing here is ever committed.
struct CompanyReview;
impl bilibi_agent_api::WriteHandler for CompanyReview {
    fn owner(&self) -> &'static str {
        "base/authz_agent"
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn bilibi_agent_api::OperationClient,
        scope: &'a Scope,
        input: &'a serde_json::Value,
    ) -> bilibi_agent_api::OperationFuture<'a> {
        bilibi_agent_api::ReadHandler::call(&CompanyRead, client, scope, input)
    }
    fn commit<'a>(
        &'a self,
        _tx: &'a mut bilibi_database::MutationTransaction<'_>,
        _scope: &'a Scope,
        _input: &'a serde_json::Value,
    ) -> bilibi_agent_api::OperationFuture<'a> {
        Box::pin(async { Err(bilibi_agent_api::Error::WritesNotEnabled) })
    }
}
const COMPANY_REVIEW: &str = "base.authz_agent.company_scope_proof.review";
inventory::submit! { Contribution::new(bilibi_agent_api::DEFINITIONS,"assignment-bounds.company-review",Provenance {module:"base/authz_agent",source:file!(),line:line!()}, &bilibi_agent_api::Definitions {
    operations:&[bilibi_agent_api::Operation {key:COMPANY_REVIEW,title:"Review a company-scoped proof change",summary:"Disposable owner company proof",keywords:&[],capability:VIEW,input:company_input,output:company_output,handler:bilibi_agent_api::Handler::SafeWrite(&CompanyReview),channels:bilibi_agent_api::Channels::Every,step_up:&[]}],guides:&[],
}) }

struct ProofIdentity(Scope);
impl bilibi_agent_api::plans::PlanAuthority for ProofIdentity {
    fn verify<'a>(
        &'a self,
        _tx: &'a tokio_postgres::Transaction<'_>,
    ) -> bilibi_tenancy::ProofFuture<'a, bilibi_agent_api::plans::PlanIdentity> {
        Box::pin(async move {
            Ok(bilibi_agent_api::plans::PlanIdentity {
                scope: self.0.clone(),
                credential_binding: "assignment-bounds-proof".into(),
            })
        })
    }
}

struct Proof {
    boundary: Arc<MutationBoundary>,
    grants: Arc<Grants>,
    admin: Scope,
}
impl Proof {
    async fn assign(
        &self,
        user: i64,
        role: i64,
        assigned: bool,
        bounds: &Assignment,
    ) -> Result<()> {
        let mut client = bilibi_walkthrough_fixture::checking().await?;
        let mut tx = self
            .boundary
            .begin(
                &mut client,
                self.admin.mutation_context("authz.assignment.proof"),
            )
            .await?;
        self.grants
            .assign_role_with_in(&mut tx, &self.admin, user, role, assigned, bounds)
            .await?;
        tx.commit().await
    }
    async fn read(&self, db: &Db, scope: &Scope, company: i64, allowed: bool) -> Result<()> {
        let client = db.get().await?;
        let result = bilibi_company::authorize_work_target(&**client, scope, company, VIEW).await;
        assert_eq!(
            result.is_ok(),
            allowed,
            "company {company}, user {}",
            scope.user()
        );
        if !allowed {
            assert!(matches!(result, Err(Error::Forbidden)));
        }
        assert_eq!(
            authz::decide_in_company(&**client, scope, VIEW, Some(company))
                .await?
                .allowed,
            allowed
        );
        assert_eq!(
            authz::effective_capabilities_in_company(&**client, scope, scope.user(), Some(company))
                .await?
                .allowed
                .contains(VIEW),
            allowed
        );
        Ok(())
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_ASSIGNMENT_PROOF").as_deref() != Ok("disposable") {
        return Err(
            "Set BILIBI_ASSIGNMENT_PROOF=disposable on a fresh migrated/seeded database.".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants
        .reconcile(db)
        .await
        .map_err(|e| format!("reconciliation: {e}"))?;
    let users = app
        .services
        .get::<bilibi_user::UserService>("core/user.accounts")?;
    println!("Fixture installed and role vocabulary reconciled.");
    let client = bilibi_walkthrough_fixture::checking().await?;
    let admin = auth.authenticate(&**client, 1, 4, String::new()).await?;
    let first = auth.authenticate(&**client, 1, 1, String::new()).await?;
    let second = auth.authenticate(&**client, 1, 7, String::new()).await?;
    for worker in [&first, &second] {
        for company in [1, 2] {
            // The fixture already owns one desk each. A mutation with no
            // affected row is refused by MutationBoundary, so add only missing desks.
            if !bilibi_company::reachable(&**client, worker, company.try_into()?).await? {
                users
                    .set_desk(db, &admin, company, worker.user(), true)
                    .await
                    .map_err(|e| format!("desk company {company}, user {}: {e}", worker.user()))?;
            }
        }
    }
    let first = auth.authenticate(&**client, 1, 1, String::new()).await?;
    let second = auth.authenticate(&**client, 1, 7, String::new()).await?;
    let reader: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='engagement_reader'",
            &[],
        )
        .await?
        .get(0);
    let global: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='unscoped_reader'",
            &[],
        )
        .await?
        .get(0);
    let core_admin: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='core_admin'",
            &[],
        )
        .await?
        .get(0);
    drop(client);
    let proof = Proof {
        boundary: app.services.get("base/database.mutations")?,
        grants: grants.clone(),
        admin,
    };
    let today: String = db
        .get()
        .await?
        .query_one("SELECT base_company_today(1,1)::text", &[])
        .await?
        .get(0);
    let mut bounds = Assignment {
        company_id: Some(1),
        valid_from: Some(today.clone()),
        valid_until: Some(today),
        purpose: "Verified appointment; records inspection".into(),
    };
    assert!(proof
        .assign(first.user(), reader, true, &Assignment::default())
        .await
        .is_err());
    assert!(proof
        .assign(first.user(), core_admin, true, &bounds)
        .await
        .is_err());
    assert!(proof
        .assign(first.user(), global, true, &bounds)
        .await
        .is_err());
    let mut other = bounds.clone();
    other.company_id = Some(100);
    assert!(proof
        .assign(first.user(), reader, true, &other)
        .await
        .is_err());
    println!(
        "Refused missing company/purpose, scoped grant-all, tenant-only keys and another tenant."
    );
    let indefinite = Assignment {
        company_id: Some(1),
        purpose: "Indefinite appointment; explicit revocation".into(),
        ..Assignment::default()
    };
    proof
        .assign(first.user(), reader, true, &indefinite)
        .await?;
    proof.read(db, &first, 1, true).await?;
    println!("Both dates are optional; a company engagement may start now with no end date.");
    proof.assign(first.user(), reader, true, &bounds).await?;
    proof.read(db, &first, 1, true).await?;
    proof.read(db, &first, 2, false).await?;
    proof.read(db, &second, 1, false).await?;
    other = bounds.clone();
    other.company_id = Some(2);
    proof.assign(second.user(), reader, true, &other).await?;
    proof.read(db, &second, 2, true).await?;
    proof.read(db, &second, 1, false).await?;
    let client = db.get().await?;
    let other_current = auth
        .reprove_work_company(&**client, &second, 1.try_into()?)
        .await?;
    db.release();
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let answer = registry
        .read(
            db,
            &other_current,
            COMPANY_READ,
            &serde_json::json!({"company_id":2}),
        )
        .await?;
    assert_eq!(answer["result"]["company_id"], 2);
    assert_eq!(other_current.current_company().map(|id| id.get()), Some(1));
    assert!(registry
        .read(
            db,
            &second,
            COMPANY_READ,
            &serde_json::json!({"company_id":1})
        )
        .await
        .is_err());
    println!("Operation reads use their explicit company without changing the selected desk.");
    let plans = app
        .services
        .get::<bilibi_agent_api::plans::Plans>("base/agent_api.plans")?;
    for (company, valid) in [(2, true), (1, false)] {
        let review = plans
            .preview(
                db,
                &ProofIdentity(other_current.clone()),
                &[bilibi_agent_api::plans::PlannedOperation {
                    key: COMPANY_REVIEW.into(),
                    input: serde_json::json!({"company_id":company}),
                }],
            )
            .await?;
        assert_eq!(review["valid"], valid, "plan preview, company {company}");
        if !valid {
            assert_eq!(
                review["results"][0]["error"]["code"], "missing_capability",
                "plan preview, company {company}"
            );
        }
    }
    println!("Plan previews decide the grant against the operation's company: company 2 passes, company 1 refuses.");
    println!("Two people with desks in both companies retain different company grants.");
    proof.assign(first.user(), reader, true, &other).await?;
    proof.assign(first.user(), reader, false, &bounds).await?;
    proof.read(db, &first, 1, false).await?;
    proof.read(db, &first, 2, true).await?;
    proof.assign(first.user(), reader, true, &bounds).await?;
    bounds.valid_from = Some("9999-01-01".into());
    bounds.valid_until = Some("9999-12-31".into());
    proof.assign(first.user(), reader, true, &bounds).await?;
    proof.read(db, &first, 1, false).await?;
    bounds.valid_from = Some("2000-01-01".into());
    bounds.valid_until = Some("2000-01-01".into());
    proof.assign(first.user(), reader, true, &bounds).await?;
    proof.read(db, &first, 1, false).await?;
    println!(
        "Exact-company revocation, future start and inclusive end dates recheck retained scopes."
    );
    grants
        .set_direct(
            db,
            &proof.admin,
            second.user(),
            VIEW,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    proof.read(db, &second, 2, false).await?;
    grants
        .set_direct(db, &proof.admin, second.user(), VIEW, None)
        .await?;
    proof.read(db, &second, 2, true).await?;
    proof
        .assign(first.user(), global, true, &Assignment::default())
        .await?;
    let client = db.get().await?;
    assert!(
        authz::decide_in_company(&**client, &first, GLOBAL, None)
            .await?
            .allowed
    );
    assert!(
        authz::decide_in_company(&**client, &first, GLOBAL, Some(2))
            .await?
            .allowed
    );
    assert!(
        !authz::effective_capabilities_in_company(&**client, &second, second.user(), None)
            .await?
            .allowed
            .contains(VIEW)
    );
    let rows = authz::roles::assignments(&**client, &proof.admin, first.user()).await?;
    assert!(rows
        .iter()
        .any(|r| r.role.id == reader && r.bounds.company_id == Some(1) && !r.effective));
    assert!(rows
        .iter()
        .any(|r| r.role.id == reader && r.bounds.company_id == Some(2) && r.effective));
    let actions: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE auditable_type='authz.principal_role'",
            &[],
        )
        .await?
        .get(0);
    assert!(actions > 0);
    println!("Direct deny wins; unscoped grants keep tenant reach; expired assignments remain inspectable; {actions} audited assignment changes.");
    let context_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='context_reader'",
            &[],
        )
        .await?
        .get(0);
    db.release();
    grants
        .set_direct(
            db,
            &proof.admin,
            first.user(),
            "admin.authz.role.update",
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await?;
    grants
        .set_direct(
            db,
            &proof.admin,
            first.user(),
            "admin.authz.system-principal.grant",
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await?;
    let client = db.get().await?;
    let delegated = auth
        .reprove_work_company(&**client, &first, 2.try_into()?)
        .await?;
    db.release();
    assert!(matches!(
        grants
            .set_direct(
                db,
                &delegated,
                second.user(),
                VIEW,
                Some(bilibi_authz::grants::Direct::Allow(
                    bilibi_authz::Reach::All
                ))
            )
            .await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        grants
            .assign_role(db, &delegated, second.user(), context_role, true)
            .await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        grants
            .set_system(
                db,
                &delegated,
                "reference-engagement-reader",
                VIEW,
                Some(true)
            )
            .await,
        Err(Error::Forbidden)
    ));
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let mut tx = proof
        .boundary
        .begin(
            &mut client,
            delegated.mutation_context("authz.identity_policy.proof"),
        )
        .await?;
    assert!(matches!(
        grants
            .configure_identity_roles_in(
                &mut tx,
                &delegated,
                2.try_into()?,
                "reference-company-identity",
                &[context_role]
            )
            .await,
        Err(Error::Forbidden)
    ));
    drop(tx);
    drop(client);
    proof.read(db, &second, 1, false).await?;
    println!("Company-limited authority cannot become an unscoped role, direct grant, provider mapping or named-principal grant.");

    // #537: taking access away is bounded. The delegated administrator holds
    // admin.authz.role.update but not full access.
    let client = db.get().await?;
    let full: i64 = client
        .query_one(
            "SELECT p.role_id FROM principal_roles p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=1 AND p.user_id=$1 AND r.grant_all AND p.company_id IS NULL ORDER BY p.role_id LIMIT 1",
            &[&proof.admin.user()],
        )
        .await?
        .get(0);
    db.release();
    assert!(matches!(
        grants
            .assign_role(db, &delegated, proof.admin.user(), full, false)
            .await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        grants
            .set_direct(
                db,
                &delegated,
                proof.admin.user(),
                "companies.view",
                Some(bilibi_authz::grants::Direct::Deny)
            )
            .await,
        Err(Error::Forbidden)
    ));
    let client = db.get().await?;
    let still_full =
        authz::effective_capabilities_in_company(&**client, &proof.admin, proof.admin.user(), None)
            .await?;
    assert!(still_full.grant_all && still_full.allowed.contains("companies.view"));
    // Only the administrator holds full access for a moment: their own last
    // full-access assignment cannot go.
    let others = client
        .query(
            "DELETE FROM principal_roles p USING roles r WHERE r.tenant_id=p.tenant_id AND r.id=p.role_id AND r.grant_all AND p.tenant_id=1 AND p.user_id<>$1 RETURNING p.user_id,p.role_id",
            &[&proof.admin.user()],
        )
        .await?;
    db.release();
    let last = proof
        .assign(proof.admin.user(), full, false, &Assignment::default())
        .await;
    let client = db.get().await?;
    for row in &others {
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,$2) ON CONFLICT DO NOTHING",
                &[&row.get::<_, i64>(0), &row.get::<_, i64>(1)],
            )
            .await?;
    }
    db.release();
    assert!(matches!(last, Err(Error::Refused(_))), "{last:?}");
    println!("A narrower role administrator cannot remove a full-access role or deny a full-access account; the last full-access assignment stays.");

    // The key that sets and clears direct rules keeps a holder as well. For
    // a moment every other holder is denied it: the administrator cannot deny
    // it on their own account, because nobody could clear that deny. With
    // another holder the deny saves.
    const ROLE_UPDATE: &str = "admin.authz.role.update";
    let client = db.get().await?;
    let other_holders: Vec<i64> = authz::holders(&**client, 1, ROLE_UPDATE, 500)
        .await?
        .into_iter()
        .filter(|user| *user != proof.admin.user())
        .collect();
    assert!(!other_holders.is_empty());
    let kept_rules = client
        .query(
            "SELECT user_id,is_allowed,reach FROM principal_capabilities WHERE tenant_id=1 AND capability=$1 AND user_id=ANY($2)",
            &[&ROLE_UPDATE, &other_holders],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) SELECT 1,id,$1,false,'all' FROM unnest($2::bigint[]) id ON CONFLICT(tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&ROLE_UPDATE, &other_holders],
        )
        .await?;
    db.release();
    let alone = grants
        .set_direct(
            db,
            &proof.admin,
            proof.admin.user(),
            ROLE_UPDATE,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await;
    let client = db.get().await?;
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND capability=$1 AND user_id=ANY($2)",
            &[&ROLE_UPDATE, &other_holders],
        )
        .await?;
    for row in &kept_rules {
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES(1,$1,$2,$3,$4)",
                &[
                    &row.get::<_, i64>(0),
                    &ROLE_UPDATE,
                    &row.get::<_, bool>(1),
                    &row.get::<_, String>(2),
                ],
            )
            .await?;
    }
    db.release();
    assert!(
        matches!(&alone, Err(Error::Refused(reason)) if reason.contains("last account that can change roles and permissions")),
        "{alone:?}"
    );
    let shared = grants
        .set_direct(
            db,
            &proof.admin,
            proof.admin.user(),
            ROLE_UPDATE,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await;
    let client = db.get().await?;
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id=$1 AND capability=$2",
            &[&proof.admin.user(), &ROLE_UPDATE],
        )
        .await?;
    db.release();
    assert!(shared.is_ok(), "{shared:?}");
    println!("The only account that can change roles and permissions cannot deny itself that; with another such account it can.");

    // The last Tenant Owner stays too. For a moment the tenant has no
    // full-access account and one Tenant Owner, who cannot remove their own
    // role; once another person holds it, they can.
    let client = db.get().await?;
    let owner_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=1 AND code='tenant_owner' AND is_system",
            &[],
        )
        .await?
        .get(0);
    let set_aside = client
        .query(
            "DELETE FROM principal_roles p USING roles r WHERE r.tenant_id=p.tenant_id AND r.id=p.role_id AND (r.grant_all OR p.role_id=$1) AND p.tenant_id=1 RETURNING p.user_id,p.role_id",
            &[&owner_role],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,$2)",
            &[&second.user(), &owner_role],
        )
        .await?;
    let sole = grants
        .assign_role(db, &second, second.user(), owner_role, false)
        .await;
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,$2)",
            &[&first.user(), &owner_role],
        )
        .await?;
    let shared = grants
        .assign_role(db, &second, second.user(), owner_role, false)
        .await;
    let client = db.get().await?;
    client
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=1 AND role_id=$1",
            &[&owner_role],
        )
        .await?;
    for row in &set_aside {
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES(1,$1,$2) ON CONFLICT DO NOTHING",
                &[&row.get::<_, i64>(0), &row.get::<_, i64>(1)],
            )
            .await?;
    }
    assert!(
        matches!(&sole, Err(Error::Refused(reason)) if reason.contains("last Tenant Owner")),
        "{sole:?}"
    );
    assert!(shared.is_ok(), "{shared:?}");
    println!(
        "The only Tenant Owner cannot remove their own role; with a second Tenant Owner they can."
    );

    let mut client = bilibi_walkthrough_fixture::checking().await?;
    let mut tx = proof
        .boundary
        .begin(
            &mut client,
            proof
                .admin
                .mutation_context("authz.provider_assignment.proof"),
        )
        .await?;
    grants
        .configure_identity_roles_in(
            &mut tx,
            &proof.admin,
            1.try_into()?,
            "reference-assignment-status",
            &[global],
        )
        .await?;
    grants
        .apply_identity_roles_in(&mut tx, &first, "reference-assignment-status", &[global])
        .await?;
    tx.commit().await?;
    drop(client);
    for (from, until, effective) in [
        (None, Some("2000-01-01"), false),
        (Some("9999-01-01"), None, false),
        (None, None, true),
    ] {
        proof
            .assign(
                first.user(),
                global,
                true,
                &Assignment {
                    valid_from: from.map(str::to_owned),
                    valid_until: until.map(str::to_owned),
                    ..Assignment::default()
                },
            )
            .await?;
        let client = db.get().await?;
        let manual = authz::roles::assignments(&**client, &proof.admin, first.user()).await?;
        assert_eq!(
            manual
                .iter()
                .find(|a| a.role.id == global)
                .unwrap()
                .effective,
            effective,
            "manual assignment status must not inherit provider membership"
        );
        assert!(
            authz::roles::provider_assignments(&**client, &proof.admin, first.user())
                .await?
                .iter()
                .any(|role| role.id == global)
        );
        assert!(authz::decide(&**client, &first, GLOBAL).await?.allowed);
    }
    println!("Expired and future manual assignments stay inactive beside an effective provider grant; current manual assignments remain current.");

    // #537: two administrators changing two operations of the Step-up policy
    // at once both keep their change. The first holds its transaction open
    // while the second edits, then commits.
    let step_up = app
        .services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    let (role_key, principal_key) = (
        "base.authz.role_capability.set",
        "base.authz.system_principal.set",
    );
    let mut first_client = bilibi_walkthrough_fixture::checking().await?;
    let mut first_tx = proof
        .boundary
        .begin(
            &mut first_client,
            proof.admin.mutation_context("step_up.mode.save"),
        )
        .await?;
    step_up
        .set_mode(
            &mut first_tx,
            &proof.admin,
            role_key,
            Some(bilibi_step_up::Mode::EveryTime),
        )
        .await?;
    let second_edit = async {
        let client = db.get_mut().await?;
        let mut tx = proof
            .boundary
            .begin(client, proof.admin.mutation_context("step_up.mode.save"))
            .await?;
        step_up
            .set_mode(
                &mut tx,
                &proof.admin,
                principal_key,
                Some(bilibi_step_up::Mode::EveryTime),
            )
            .await?;
        tx.commit().await
    };
    let first_commit = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        first_tx.commit().await
    };
    let (second, first) = tokio::join!(second_edit, first_commit);
    first?;
    second?;
    let chosen: Vec<&str> = step_up
        .rules(&proof.admin)
        .await?
        .into_iter()
        .filter(|rule| rule.choice == Some(bilibi_step_up::Mode::EveryTime))
        .map(|rule| rule.declared.operation.key)
        .collect();
    assert!(
        chosen.contains(&role_key) && chosen.contains(&principal_key),
        "{chosen:?}"
    );
    let client = db.get_mut().await?;
    let mut tx = proof
        .boundary
        .begin(client, proof.admin.mutation_context("step_up.mode.save"))
        .await?;
    step_up
        .set_mode(&mut tx, &proof.admin, role_key, None)
        .await?;
    step_up
        .set_mode(&mut tx, &proof.admin, principal_key, None)
        .await?;
    tx.commit().await?;
    println!("Two Step-up policy edits at the same time both stay.");

    Ok(())
}
