//! The operator names an owner while creating a tenant, then seats their own
//! sign-in there from the tenant's setup, as `core.tenant.setup` describes.
use super::{Browser, Checks, Error};
use bilibi_agent_api::{
    plans::{PlannedOperation, Plans},
    Registry,
};
use bilibi_database::Db;
use bilibi_tenancy::{Authentication, Scope};
use serde_json::{json, Value};

const DESK_SET: &str = "core.user.desk.set";
const DESK_LIST: &str = "core.user.desk.list";

pub(super) struct Fixture<'a> {
    pub plans: &'a Plans,
    pub registry: &'a Registry,
    pub authentication: &'a Authentication,
    pub users: &'a bilibi_user::UserService,
    pub operator: &'a Scope,
    pub browser: &'a Browser<'a>,
}

impl Fixture<'_> {
    async fn create(&self, db: &mut Db, name: &str, owner_email: &str) -> Result<Value, Error> {
        let done = self
            .plans
            .commit(
                db,
                self.operator,
                self.browser,
                &[PlannedOperation {
                    key: "core.tenant.tenant.create".into(),
                    input: json!({
                        "name": name,
                        "primary_company": format!("{name} Trading"),
                        "additional_companies": [format!("{name} Service")],
                        "owner_email": owner_email,
                    }),
                }],
            )
            .await?;
        Ok(done["results"][0].clone())
    }
    pub(super) async fn setup(&self, db: &Db, tenant: i64) -> Result<Scope, Error> {
        let client = db.get().await?;
        Ok(self
            .authentication
            .for_tenant_setup(&**client, self.operator, tenant)
            .await?)
    }
    /// Commits one desk and answers the refusal's JSON text, if any.
    pub(super) async fn desk(
        &self,
        db: &mut Db,
        setup: &Scope,
        company: i64,
        user: i64,
    ) -> Result<(), String> {
        let authority = self.plans.tenant_setup(self.browser, setup.tenant());
        self.plans
            .commit(
                db,
                setup,
                &authority,
                &[PlannedOperation {
                    key: DESK_SET.into(),
                    input: json!({"company_id": company, "user_id": user, "assigned": true}),
                }],
            )
            .await
            .map(|_| ())
            .map_err(|error| match error {
                bilibi_agent_api::Error::PlanRejected(results) => results.to_string(),
                other => format!("{other:?}"),
            })
    }
    async fn desks(&self, db: &mut Db, scope: &Scope, input: Value) -> Result<Vec<Value>, Error> {
        let read = self.registry.read(db, scope, DESK_LIST, &input).await?;
        Ok(read["result"].as_array().cloned().unwrap_or_default())
    }
}

/// The record a commit says it made, read through its own declaration.
fn created(step: &Value) -> (Option<&str>, Option<i64>) {
    (
        step["created"]["kind"].as_str(),
        step["created"]["id_pointer"]
            .as_str()
            .and_then(|pointer| step["result"]["result"].pointer(pointer))
            .and_then(Value::as_i64),
    )
}

fn company(step: &Value, index: usize) -> i64 {
    step["result"]["result"]["companies"][index]["id"]
        .as_i64()
        .unwrap_or_default()
}

pub(super) async fn check(
    db: &mut Db,
    checks: &mut Checks,
    fixture: &Fixture<'_>,
) -> Result<(), Error> {
    println!("== 5c. the operator seats their own sign-in as a new tenant's owner");
    let made = fixture
        .create(db, "Northwind", &fixture.operator.email)
        .await?;
    let (kind, tenant) = created(&made);
    let tenant = tenant.ok_or("the tenant create declares no created id")?;
    let owner = &made["result"]["result"]["owner"];
    let user = owner["user_id"].as_i64().unwrap_or_default();
    let (primary, service) = (company(&made, 0), company(&made, 1));
    println!("  created {kind:?}, owner {owner}");
    checks.check(
        "the commit declares the tenant it created",
        kind == Some("tenant"),
    );
    checks.check(
        "the commit says where the owner's desk is, and that they do not have it yet",
        owner["desk"]["company_id"] == primary && owner["desk"]["assigned"] == false,
    );

    let setup = fixture.setup(db, tenant).await?;
    let before = fixture.desks(db, &setup, json!({})).await?;
    checks.check(
        "core.user.desk.list shows the owner without a desk",
        before.len() == 1 && before[0]["user_id"] == user && before[0]["company_id"].is_null(),
    );

    // An additional company is the tenant's own for setup once it stands under
    // the primary one (ADR 36); until then it is closed like a customer.
    let outside = fixture.desk(db, &setup, service, user).await;
    checks.check(
        "a company outside the primary company's hierarchy stays closed",
        outside.is_err_and(|reason| reason.contains("target_not_allowed")),
    );
    db.get()
        .await?
        .execute(
            "UPDATE companies SET parent_id=$2 WHERE id=$1",
            &[&service, &primary],
        )
        .await?;

    // Refusals first: none may leave a Person behind.
    let elsewhere = fixture.desk(db, &setup, service, user).await;
    println!("  another company first: {elsewhere:?}");
    checks.check(
        "the first desk is refused outside the primary company, which is named",
        elsewhere.is_err_and(|reason| reason.contains("Northwind Trading")),
    );
    let stranger: i64 = {
        let client = db.get().await?;
        let identity: i64 = client
            .query_one(
                "INSERT INTO user_identities(kind,email,password_hash,last_tenant_id) SELECT kind,'stranger@northwind.example.test',password_hash,$1 FROM user_identities WHERE id=(SELECT identity_id FROM users WHERE id=5) RETURNING id",
                &[&tenant],
            )
            .await?
            .get(0);
        client
            .query_one(
                "INSERT INTO users(tenant_id,identity_id,name) VALUES($1,$2,'Stranger') RETURNING id",
                &[&tenant, &identity],
            )
            .await?
            .get(0)
    };
    let refused = fixture.desk(db, &setup, primary, stranger).await;
    println!("  someone else's account: {refused:?}");
    checks.check(
        "another account without a contact record is refused",
        refused.is_err_and(|reason| reason.contains("only to your own sign-in")),
    );
    // Even when that account is an owner added with another operator's sign-in.
    db.get()
        .await?
        .execute(
            "UPDATE user_tenant_owner_bootstraps SET user_id=$2 WHERE tenant_id=$1",
            &[&tenant, &stranger],
        )
        .await?;
    let other_owner = fixture.desk(db, &setup, primary, stranger).await;
    db.get()
        .await?
        .execute(
            "UPDATE user_tenant_owner_bootstraps SET user_id=$2 WHERE tenant_id=$1",
            &[&tenant, &user],
        )
        .await?;
    checks.check(
        "an owner added with another sign-in is refused",
        other_owner.is_err_and(|reason| reason.contains("only to your own sign-in")),
    );
    let persons: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM persons WHERE tenant_id=$1",
            &[&tenant],
        )
        .await?
        .get(0);
    checks.check("no refusal created a contact record", persons == 0);

    let seated = fixture.desk(db, &setup, primary, user).await;
    println!("  the owner's first desk: {seated:?}");
    let facts = db
        .get()
        .await?
        .query_one(
            "SELECT u.person_id IS NOT NULL,
                    EXISTS(SELECT 1 FROM user_desks d WHERE d.tenant_id=u.tenant_id AND d.person_id=u.person_id AND d.company_id=$3),
                    EXISTS(SELECT 1 FROM person_affiliations a WHERE a.tenant_id=u.tenant_id AND a.person_id=u.person_id AND a.organisation_id=$3),
                    (SELECT count(DISTINCT m.auditable_type) FROM base_audit_mutations m WHERE m.tenant_id=$1 AND m.actor_id=$4 AND m.actor_tenant_id=$5 AND m.auditable_type IN ('person','affiliation','user.desk'))
             FROM users u WHERE u.tenant_id=$1 AND u.id=$2",
            &[
                &tenant,
                &user,
                &primary,
                &fixture.operator.user(),
                &fixture.operator.tenant(),
            ],
        )
        .await?;
    checks.check(
        "the owner has a contact record, an affiliation and a desk in the primary company",
        seated.is_ok() && facts.get(0) && facts.get(1) && facts.get(2),
    );
    checks.check(
        "that tenant's audit trail names the operator for all three",
        facts.get::<_, i64>(3) == 3,
    );
    let again = fixture.desk(db, &setup, primary, user).await;
    checks.check(
        "the same desk again is refused with a plain reason",
        again.is_err_and(|reason| reason.contains("already has a desk")),
    );
    checks.check(
        "a further company follows by the ordinary rule",
        fixture.desk(db, &setup, service, user).await.is_ok(),
    );

    // The owner's own first visit finds the seat and adds nothing.
    let entered = {
        let client = db.get().await?;
        fixture
            .authentication
            .authenticate(&**client, tenant, user, String::new())
            .await?
    };
    checks.check(
        "the owner's first visit seats nobody twice",
        !fixture.users.seat_acting_member(db, &entered).await?,
    );

    println!("== 5d. core.user.desk.list stays in its tenant and filters");
    let all = fixture.desks(db, &setup, json!({})).await?;
    let one = fixture
        .desks(db, &setup, json!({"company_id": service}))
        .await?;
    let none = fixture
        .desks(db, &setup, json!({"search": "no desk"}))
        .await?;
    let foreign = fixture.desks(db, &setup, json!({"company_id": 1})).await?;
    println!("  {} rows, {} at one company", all.len(), one.len());
    checks.check(
        "two desks and the account without one are listed",
        all.len() == 3 && one.len() == 1 && one[0]["user_id"] == user,
    );
    checks.check(
        "staff without a desk can be found",
        none.len() == 1 && none[0]["user_id"] == stranger,
    );
    checks.check("another tenant's company shows nothing", foreign.is_empty());
    let past = fixture
        .registry
        .read(db, &setup, DESK_LIST, &json!({"page": 9}))
        .await?;
    println!("  page 9: {past}");
    checks.check(
        "a page past the end still reports the total",
        past.to_string().contains("\"total\":3"),
    );
    let nobody = {
        let client = db.get().await?;
        fixture
            .authentication
            .authenticate(&**client, tenant, stranger, String::new())
            .await?
    };
    let unpermitted = fixture
        .registry
        .read(db, &nobody, DESK_LIST, &json!({}))
        .await;
    checks.check(
        "without admin.user.view the list is refused",
        matches!(
            unpermitted,
            Err(bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(bilibi_database::Error::Forbidden))
        ),
    );

    println!("== 5e. an invited owner, and created records");
    let made = fixture
        .create(db, "Southwind", "owner@southwind.example.test")
        .await?;
    let invited = &made["result"]["result"]["owner"];
    println!("  owner {invited}");
    let tenant = created(&made).1.ok_or("no created tenant id")?;
    let setup = fixture.setup(db, tenant).await?;
    let early = fixture
        .desk(
            db,
            &setup,
            company(&made, 0),
            invited["user_id"].as_i64().unwrap_or_default(),
        )
        .await;
    println!("  desk before accepting: {early:?}");
    checks.check(
        "a desk before the invitation is accepted is refused with that reason",
        early.is_err_and(|reason| reason.contains("has not accepted their invitation")),
    );
    let authority = fixture.plans.tenant_setup(fixture.browser, tenant);
    let member = fixture
        .plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "core.user.invitation.create".into(),
                input: json!({"name": "Member", "email": "member@southwind.example.test", "company_id": company(&made, 0)}),
            }],
        )
        .await?;
    let (kind, id) = created(&member["results"][0]);
    checks.check(
        "core.user.invitation.create declares the invitation it created",
        kind == Some("invitation") && id.is_some_and(|id| id > 0),
    );
    Ok(())
}
