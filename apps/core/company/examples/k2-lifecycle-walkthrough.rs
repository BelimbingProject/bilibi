//! Manual inspection of real lifecycle services on a disposable migrated
//! database. Includes deliberate audit failure and
//! two concurrent connections; never run against a shared database.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_company::{
    account_eligibility, lifecycle_operations, lock_account_company, CompanyService, CreateOutcome,
    Edit, LifecycleOperation, NewCompany, SERVICE,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::Db;
use bilibi_database::MutationBoundary;
use bilibi_party_ids::OrganisationId;
use bilibi_person::{PersonInput, PersonKind, PersonService};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
const LIFECYCLE: &str = "core.company.company.change_status";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl Agent<'_> {
    const NAME: &str = "Company lifecycle walkthrough";

    async fn connect<'a>(
        access: &'a AgentAccess,
        db: &mut Db,
        browser: &Scope,
    ) -> Result<(Agent<'a>, Scope), Error> {
        let device = access.start_device(db, CLIENT_ID, Self::NAME).await?;
        access
            .decide(db, browser, &device.user_code, Decision::Approve)
            .await?;
        tokio::time::sleep(Duration::from_secs(device.interval.try_into()?)).await;
        let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
        let claims = access.authenticate(db, &tokens.access_token, None).await?;
        let scope = access.seal(db, &claims, Self::NAME, None).await?;
        Ok((Agent { access, claims }, scope))
    }
}
impl PlanAuthority for Agent<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, Self::NAME, None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => bilibi_database::Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

fn show(label: &str, value: impl std::fmt::Debug) {
    println!("{label}: {value:?}");
}
async fn create(
    db: &mut Db,
    companies: &CompanyService,
    scope: &bilibi_tenancy::Scope,
    name: &str,
    status: &str,
) -> Result<i64, Error> {
    match companies
        .create_company(
            db,
            scope,
            &NewCompany {
                name: name.into(),
                status: Some(status.into()),
                ..NewCompany::default()
            },
        )
        .await?
    {
        CreateOutcome::Created(company) => Ok(company.id),
        CreateOutcome::Refused(errors) => Err(format!("create refused: {errors:?}").into()),
    }
}
#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_COMPANY_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_COMPANY_DEMO=disposable for this walkthrough".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35572")?;
    // The fixture's SQL grants only the company capabilities; the desk part
    // below also creates a Person and links an account, which the fixture
    // roles hold once the contributed role sets are reconciled.
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let companies = app.services.get::<CompanyService>(SERVICE)?;
    let persons = app.services.get::<PersonService>(bilibi_person::SERVICE)?;
    let mutations = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let page_contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let password = bilibi_walkthrough_fixture::PASSWORD;
    let manager_login = app.user.login(db, "manager@example.test", password).await?;
    let unassigned_staff_login = app.user.login(db, "staff@example.test", password).await?;
    let other_login = app
        .user
        .login(db, "manager@other.example.test", password)
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let unassigned_staff = app
        .security
        .guard(db, &unassigned_staff_login.token)
        .await?;
    let other = app.security.guard(db, &other_login.token).await?;
    let client = bilibi_walkthrough_fixture::checking().await?;
    let client: &tokio_postgres::Client = &client;
    let before: i64 = client
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1",
            &[&manager.user()],
        )
        .await?
        .get(0);
    let version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?
        .get(0);
    companies
        .save(
            db,
            &manager_login.token,
            &Edit {
                id: 1,
                field: "website".into(),
                value: "https://example.test".into(),
                version,
            },
        )
        .await?;
    let after: i64 = client
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1",
            &[&manager.user()],
        )
        .await?
        .get(0);
    assert_eq!(before, after, "a company edit must not notify its editor");
    println!("company edit does not notify its editor");

    println!("== AI Connect and browser lifecycle parity");
    let ai_id = create(
        db,
        &companies,
        &manager,
        "K2 AI lifecycle parity",
        "pending",
    )
    .await?;
    let browser_id = create(
        db,
        &companies,
        &manager,
        "K2 browser lifecycle parity",
        "pending",
    )
    .await?;
    let ai_version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&ai_id],
        )
        .await?
        .get(0);
    let browser_version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&browser_id],
        )
        .await?
        .get(0);
    let reason = "🌱".repeat(500);
    let padded_reason = format!("  {reason}  ");
    let lifecycle_input = |id, version| {
        json!({
            "id": id,
            "version": version,
            "operation": "activate",
            "reason": padded_reason,
        })
    };
    app.user
        .set_desk(
            db,
            &manager,
            ai_id,
            manager
                .actor()
                .person()
                .ok_or("manager has no Person")?
                .get(),
            true,
        )
        .await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;
    let ai_operation = [PlannedOperation {
        key: LIFECYCLE.into(),
        input: lifecycle_input(ai_id, ai_version),
    }];
    let review = plans.preview(db, &agent, &ai_operation).await?;
    if review["valid"] != true || review["work_company_id"] != 1 {
        return Err(
            format!("lifecycle AI preview did not keep the selected workplace: {review}").into(),
        );
    }
    let (denied, _) = Agent::connect(&access, db, &unassigned_staff).await?;
    let denied_review = plans.preview(db, &denied, &ai_operation).await?;
    if denied_review["valid"] != false {
        return Err("unassigned staff could preview another company's lifecycle change".into());
    }
    plans
        .commit(db, &agent_scope, &agent, &ai_operation)
        .await?;
    page_contracts
        .submit(
            db,
            &Call {
                scope: &manager,
                credential: &manager_login.token,
                service: "core/company.pages",
                event: "apply_lifecycle",
                contract: LIFECYCLE,
            },
            lifecycle_input(browser_id, browser_version),
        )
        .await?;
    for id in [ai_id, browser_id] {
        let audit_id = id.to_string();
        let evidence = client
            .query(
                "SELECT old_values,new_values FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='company' AND auditable_id=$1 AND old_values ? 'status'",
                &[&audit_id],
            )
            .await?;
        if !matches!(evidence.as_slice(), [row]
            if row.get::<_, Value>("old_values") == json!({"status":"pending"})
                && row.get::<_, Value>("new_values") == json!({"status":"active"}))
        {
            return Err(
                format!("company {id} did not record one pending-to-active mutation").into(),
            );
        }
        let actions = client
            .query(
                "SELECT is_retained,payload->'context' AS context FROM base_audit_actions WHERE tenant_id=1 AND event='company.activated' AND payload->'subject'->>'id'=$1",
                &[&audit_id],
            )
            .await?;
        if !matches!(actions.as_slice(), [row]
            if row.get::<_, bool>("is_retained")
                && row.get::<_, Value>("context") == json!({"from_status":"pending","to_status":"active","reason":reason}))
        {
            return Err(format!(
                "company {id} did not record one retained activation with the trimmed reason"
            )
            .into());
        }
    }
    println!("AI Connect and browser lifecycle paths, history and permission refusal verified");

    let suspend = |id, version| PlannedOperation {
        key: LIFECYCLE.into(),
        input: json!({"id":id,"version":version,"operation":"suspend"}),
    };
    let website = |id, version| PlannedOperation {
        key: "core.company.update".into(),
        input: json!({"company_id":id,"version":version,"fields":{"website":"https://lifecycle.example.test"}}),
    };
    let browser_version = browser_version + 1;
    let archive = PlannedOperation {
        key: LIFECYCLE.into(),
        input: json!({"id":browser_id,"version":browser_version,"operation":"archive"}),
    };
    for operations in [
        [suspend(browser_id, browser_version), archive.clone()],
        [
            suspend(browser_id, browser_version),
            website(browser_id, browser_version),
        ],
        [
            website(browser_id, browser_version),
            suspend(browser_id, browser_version),
        ],
    ] {
        let review = plans.preview(db, &agent, &operations).await?;
        if review["valid"] != false
            || review["results"][0]["valid"] != true
            || review["results"][1]["error"]["fields"]["version"][0]
                != "an earlier operation changes this company's version"
            || !matches!(
                plans.commit(db, &agent_scope, &agent, &operations).await,
                Err(bilibi_agent_api::Error::PlanRejected(_))
            )
        {
            return Err(format!(
                "same-company writes were not refused during plan checks: {review}"
            )
            .into());
        }
    }
    let reverse_edits = [
        website(browser_id, browser_version),
        website(1, version + 1),
    ];
    if plans.preview(db, &agent, &reverse_edits).await?["valid"] != true {
        return Err("the manager could not preview edits in reverse company order".into());
    }
    plans
        .commit(db, &agent_scope, &agent, &reverse_edits)
        .await?;
    let browser_version = browser_version + 1;
    let archive = PlannedOperation {
        key: LIFECYCLE.into(),
        input: json!({"id":browser_id,"version":browser_version,"operation":"archive"}),
    };
    let zone = PlannedOperation {
        key: "core.company.time_zone.set".into(),
        input: json!({"company_id":browser_id,"time_zone":"Asia/Kuala_Lumpur"}),
    };
    let address = PlannedOperation {
        key: "core.address.company.create_and_attach".into(),
        input: json!({
            "company_id":browser_id,
            "address":{"line1":"1 Market Street"},
            "attachment":{"kinds":["billing"],"is_primary":false,"priority":1}
        }),
    };
    for later in [&zone, &address] {
        let operations = [archive.clone(), later.clone()];
        let review = plans.preview(db, &agent, &operations).await?;
        if review["results"][0]["valid"] != true
            || review["results"][1]["error"]["fields"]["company_id"][0]
                != "an earlier operation archives this company"
            || !matches!(
                plans.commit(db, &agent_scope, &agent, &operations).await,
                Err(bilibi_agent_api::Error::PlanRejected(_))
            )
        {
            return Err(format!("a write after archive was not refused: {review}").into());
        }
    }
    let before_archive = [zone, address, archive];
    let review = plans.preview(db, &agent, &before_archive).await?;
    if review["valid"] != true {
        return Err(format!("writes before archive were refused: {review}").into());
    }
    plans
        .commit(db, &agent_scope, &agent, &before_archive)
        .await?;

    let mixed = [website(1, version + 2), suspend(ai_id, ai_version + 1)];
    if plans.preview(db, &agent, &mixed).await?["valid"] != true {
        return Err(
            "the manager could not preview an edit and suspension of distinct companies".into(),
        );
    }
    plans.commit(db, &agent_scope, &agent, &mixed).await?;
    let status: String = client
        .query_one(
            "SELECT status FROM companies WHERE tenant_id=1 AND id=$1",
            &[&ai_id],
        )
        .await?
        .get(0);
    if status != "suspended" {
        return Err("the manager could not suspend a company at their second desk".into());
    }

    let pending = create(
        db,
        &companies,
        &manager,
        "K2 no-op before activation",
        "pending",
    )
    .await?;
    let pending_version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&pending],
        )
        .await?
        .get(0);
    let noop = PlannedOperation {
        key: "core.company.update".into(),
        input: json!({"company_id":pending,"version":pending_version,"fields":{"custom":[]}}),
    };
    let activate = PlannedOperation {
        key: LIFECYCLE.into(),
        input: lifecycle_input(pending, pending_version),
    };
    let stale_noop = [activate.clone(), noop.clone()];
    let review = plans.preview(db, &agent, &stale_noop).await?;
    if review["results"][0]["valid"] != true
        || review["results"][1]["error"]["fields"]["version"]
            .as_array()
            .is_none()
        || !matches!(
            plans.commit(db, &agent_scope, &agent, &stale_noop).await,
            Err(bilibi_agent_api::Error::PlanRejected(_))
        )
    {
        return Err(
            format!("activation followed by a stale no-op was not refused: {review}").into(),
        );
    }
    let operations = [noop, activate];
    let review = plans.preview(db, &agent, &operations).await?;
    if review["valid"] != true {
        return Err(format!("a no-op edit blocked activation: {review}").into());
    }
    plans.commit(db, &agent_scope, &agent, &operations).await?;
    let row = client
        .query_one(
            "SELECT status,version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&pending],
        )
        .await?;
    if row.get::<_, String>("status") != "active"
        || row.get::<_, i64>("version") != pending_version + 1
    {
        return Err("activation after a no-op edit did not advance exactly one version".into());
    }

    let target = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=2",
            &[],
        )
        .await?;
    let archive = PlannedOperation {
        key: LIFECYCLE.into(),
        input: json!({"id":2,"version":target.get::<_, i64>(0),"operation":"archive"}),
    };
    let affiliation = client.query_one(
        "SELECT id,version FROM person_affiliations WHERE tenant_id=1 AND organisation_id=2 LIMIT 1", &[]
    ).await?;
    let end = PlannedOperation {
        key: "core.affiliation.end".into(),
        input: json!({"affiliation_id":affiliation.get::<_, i64>(0),"version":affiliation.get::<_, i64>(1),"effective_to":"2026-12-01"}),
    };
    let review = plans.preview(db, &agent, &[archive.clone(), end]).await?;
    if review["results"][0]["valid"] != true
        || review["results"][1]["error"]["fields"]["organisation_id"]
            .as_array()
            .is_none()
    {
        return Err(
            format!("ending an affiliation after archive was not refused: {review}").into(),
        );
    }

    let new_address = [PlannedOperation {
        key: "core.address.create".into(),
        input: json!({"address":{"line1":"2 Market Street"}}),
    }];
    plans.commit(db, &agent_scope, &agent, &new_address).await?;
    let row = client
        .query_one(
            "SELECT id,version FROM addresses WHERE tenant_id=1 AND line1='2 Market Street'",
            &[],
        )
        .await?;
    let (address, address_version): (i64, i64) = (row.get(0), row.get(1));
    let attach = PlannedOperation {
        key: "core.address.company.attach".into(),
        input: json!({"company_id":2,"address_id":address,"address_version":address_version,"attachment":{"kinds":["billing"],"is_primary":false,"priority":1}}),
    };
    let edit = PlannedOperation {
        key: "core.address.update".into(),
        input: json!({"address_id":address,"version":address_version,"address":{"line1":"3 Market Street"}}),
    };
    let with_attach = [attach.clone(), archive.clone(), edit.clone()];
    let review = plans.preview(db, &agent, &with_attach).await?;
    if review["results"][0]["valid"] != true
        || review["results"][1]["valid"] != true
        || review["results"][2]["error"]["fields"]["address_id"]
            .as_array()
            .is_none()
    {
        return Err(format!(
            "an address attached before archive did not become read-only: {review}"
        )
        .into());
    }
    plans.commit(db, &agent_scope, &agent, &[attach]).await?;
    let row = client
        .query_one(
            "SELECT id,version FROM address_attachments WHERE tenant_id=1 AND address_id=$1",
            &[&address],
        )
        .await?;
    let detach = PlannedOperation {
        key: "core.address.company.detach".into(),
        input: json!({"company_id":2,"attachment_id":row.get::<_, i64>(0),"version":row.get::<_, i64>(1)}),
    };
    let grant = PlannedOperation {
        key: "core.user.desk.set".into(),
        input: json!({"company_id":2,"person_id":1,"assigned":true}),
    };
    let review = plans.preview(db, &agent, &[archive.clone(), grant]).await?;
    if review["results"][0]["valid"] != true
        || review["results"][1]["error"]["fields"]["company_id"]
            .as_array()
            .is_none()
    {
        return Err(format!("a desk grant after archive was not refused: {review}").into());
    }
    let remove_desk = PlannedOperation {
        key: "core.user.desk.set".into(),
        input: json!({"company_id":2,"person_id":2,"assigned":false}),
    };
    app.user.set_desk(db, &manager, 1, 2, true).await?;
    let detached = [detach, archive, edit, remove_desk];
    let review = plans.preview(db, &agent, &detached).await?;
    if review["valid"] != true {
        return Err(
            format!("an address detached before archive should remain editable: {review}").into(),
        );
    }
    plans.commit(db, &agent_scope, &agent, &detached).await?;
    let line: String = client
        .query_one(
            "SELECT line1 FROM addresses WHERE tenant_id=1 AND id=$1",
            &[&address],
        )
        .await?
        .get(0);
    if line != "3 Market Street" {
        return Err("detached address did not retain the edit after archive".into());
    }

    let id = create(db, &companies, &manager, "K2 lifecycle specimen", "pending").await?;
    let org = OrganisationId::new(id)?;
    for status in ["pending", "active", "suspended", "archived"] {
        show(status, lifecycle_operations(status));
    }
    show(
        "pending customer-account eligibility",
        account_eligibility(client, 1, org).await?,
    );
    show(
        "invalid pending → reactivate",
        companies.reactivate_company(db, &manager, id, None).await,
    );
    show(
        "staff without a desk or tenant-wide reach",
        companies
            .activate_company(db, &unassigned_staff, id, None)
            .await,
    );
    show(
        "cross-tenant target",
        companies.activate_company(db, &other, id, None).await,
    );
    show(
        "too long reason",
        companies
            .activate_company(db, &manager, id, Some(&"é".repeat(501)))
            .await,
    );
    // The fixture appoints tenant 1; this part starts without an operator.
    client.execute("DELETE FROM platform_operator", &[]).await?;
    show(
        "operator proof without explicit marker",
        bilibi_tenancy::prove_operator(client, &manager)
            .await
            .map(|_| "operator"),
    );
    client
        .execute(
            "INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1)",
            &[],
        )
        .await?;
    show(
        "explicit operator fixture",
        bilibi_tenancy::prove_operator(client, &manager)
            .await
            .map(|_| "operator"),
    );
    show(
        "operator still cannot suspend tenant primary",
        companies.suspend_company(db, &manager, 1, None).await,
    );
    show(
        "operator still cannot reach another tenant",
        companies.archive_company(db, &manager, 100, None).await,
    );
    show(
        "operator identity alone does not grant tenant-wide management",
        companies
            .suspend_company(db, &unassigned_staff, id, None)
            .await,
    );
    client
        .execute("DELETE FROM platform_operator WHERE tenant_id=1", &[])
        .await?;
    let staff_person = persons
        .create(
            db,
            &manager,
            &PersonInput {
                name: "K2 desk worker".into(),
                kind: PersonKind::Human,
                email: None,
                phone: None,
            },
        )
        .await?;
    app.user
        .link_person(db, &manager, unassigned_staff.user(), staff_person.id)
        .await?;
    app.user
        .set_desk(db, &manager, id, staff_person.id.get(), true)
        .await?;
    let second_desk = create(db, &companies, &manager, "K2 clerk second desk", "pending").await?;
    app.user
        .set_desk(db, &manager, second_desk, staff_person.id.get(), true)
        .await?;
    let staff_login = app.user.login(db, "staff@example.test", password).await?;
    let staff = app.security.guard(db, &staff_login.token).await?;
    let (clerk, clerk_scope) = Agent::connect(&access, db, &staff).await?;
    let second_version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&second_desk],
        )
        .await?
        .get(0);
    let activation = [PlannedOperation {
        key: LIFECYCLE.into(),
        input: lifecycle_input(second_desk, second_version),
    }];
    let review = plans.preview(db, &clerk, &activation).await?;
    if review["work_company_id"] != id
        || review["valid"] != false
        || !matches!(
            plans.commit(db, &clerk_scope, &clerk, &activation).await,
            Err(bilibi_agent_api::Error::PlanRejected(_))
        )
    {
        return Err("a clerk seated at the first desk could activate the second".into());
    }
    let second = client
        .query_one(
            "SELECT status,version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&second_desk],
        )
        .await?;
    if second.get::<_, String>("status") != "pending"
        || second.get::<_, i64>("version") != second_version
    {
        return Err("a refused activation changed the company at the clerk's second desk".into());
    }
    show(
        "staff with a desk may activate without tenant-wide reach",
        companies
            .activate_company(db, &staff, id, Some("  Approved  "))
            .await,
    );
    show(
        "current workplace archive refused",
        companies.archive_company(db, &staff, id, None).await,
    );
    show(
        "desk session before archive",
        app.security
            .guard(db, &staff_login.token)
            .await
            .map(|_| "live"),
    );
    show(
        "primary company suspend refused",
        companies.suspend_company(db, &manager, 1, None).await,
    );
    show(
        "active → suspend",
        companies
            .suspend_company(db, &manager, id, Some("Review"))
            .await,
    );
    show(
        "suspended customer-account eligibility",
        account_eligibility(client, 1, org).await?,
    );
    show(
        "stale lifecycle dialog",
        companies
            .transition_company(
                db,
                &manager,
                id,
                LifecycleOperation::Reactivate,
                None,
                Some(1),
            )
            .await,
    );
    show(
        "suspended → reactivate",
        companies
            .reactivate_company(db, &manager, id, Some(&"é".repeat(500)))
            .await,
    );
    show(
        "generic status edit refused",
        companies
            .save(
                db,
                &manager_login.token,
                &Edit {
                    id,
                    field: "status".into(),
                    value: "archived".into(),
                    version: 4,
                },
            )
            .await,
    );

    // Real PostgreSQL audit refusal: the mutation and semantic action must
    // both roll back even when the caller handles the error.
    client.batch_execute("CREATE FUNCTION k2_refuse_action() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.event='company.archived' AND NEW.payload->'context'->>'reason'='K2 audit failure demonstration' THEN RAISE EXCEPTION 'K2 deliberate audit refusal'; END IF; RETURN NEW; END $$; CREATE TRIGGER k2_refuse_action BEFORE INSERT ON base_audit_actions FOR EACH ROW EXECUTE FUNCTION k2_refuse_action()").await?;
    show(
        "audit action refusal",
        companies
            .archive_company(db, &manager, id, Some("K2 audit failure demonstration"))
            .await,
    );
    let after_failure = client
        .query_one(
            "SELECT status,version FROM companies WHERE tenant_id=1 AND id=$1",
            &[&id],
        )
        .await?;
    show(
        "status/version after failed audit",
        (
            after_failure.get::<_, String>(0),
            after_failure.get::<_, i64>(1),
        ),
    );
    client
        .batch_execute(
            "DROP TRIGGER k2_refuse_action ON base_audit_actions; DROP FUNCTION k2_refuse_action()",
        )
        .await?;

    let mut first = bilibi_walkthrough_fixture::checking().await?;
    let mut tx = mutations
        .begin(
            &mut first,
            manager.mutation_context("company.customer-account-lock.demonstration"),
        )
        .await?;
    show(
        "customer-account write wins company lock",
        lock_account_company(tx.sql(), &manager, org).await,
    );
    let concurrently = {
        let companies = companies.clone();
        let manager = manager.clone();
        tokio::spawn({
            let mut db = pool.open();
            async move {
                companies
                    .archive_company(&mut db, &manager, id, Some("Closed"))
                    .await
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    show(
        "archive waits behind customer-account lock",
        !concurrently.is_finished(),
    );
    let waiters:i64 = client.query_one("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE 'SELECT % FROM companies%FOR NO KEY UPDATE'",&[]).await?.get(0);
    show("PostgreSQL company-row lock waiters", waiters);
    show(
        "owned child insert while archive waits (tenant FK remains compatible)",
        bilibi_company::create_department(&mut tx, &manager, id, 1, "active").await,
    );
    tx.commit().await?;
    show(
        "archive after account transaction releases",
        concurrently.await?,
    );
    show(
        "archived customer-account eligibility",
        account_eligibility(client, 1, org).await?,
    );
    let tx = mutations
        .begin(
            &mut first,
            manager.mutation_context("company.customer-account-lock.demonstration"),
        )
        .await?;
    show(
        "customer-account write after archive",
        lock_account_company(tx.sql(), &manager, org).await,
    );
    tx.rollback().await?;
    show(
        "desk session after archive",
        app.security
            .guard(db, &staff_login.token)
            .await
            .map(|_| "live"),
    );
    show(
        "archive is final",
        companies.reactivate_company(db, &manager, id, None).await,
    );
    show(
        "archived company facts",
        companies
            .save(
                db,
                &manager_login.token,
                &Edit {
                    id,
                    field: "name".into(),
                    value: "Forged edit".into(),
                    version: 5,
                },
            )
            .await,
    );
    show(
        "archived company child write",
        companies
            .create_department(db, &manager, id, 1, "active")
            .await,
    );
    show(
        "cross-tenant customer-account eligibility",
        account_eligibility(client, 2, org).await?,
    );
    show(
        "tenant-wide IDs retain archived company",
        bilibi_company::list_tenant_company_ids(client, &manager)
            .await?
            .contains(&org),
    );
    let row = client.query_one("SELECT count(*),count(*) FILTER (WHERE is_retained) FROM base_audit_actions WHERE event='company.archived' AND payload->'subject'->>'id'=$1", &[&id.to_string()]).await?;
    println!(
        "archive semantic actions={}, retained={}",
        row.get::<_, i64>(0),
        row.get::<_, i64>(1)
    );
    for login in [&manager_login, &other_login] {
        app.user.logout(db, &login.token, &login.csrf).await?;
    }
    println!("Inspect /companies/{id}: archived company remains readable. Lifecycle dialogs and full page parity follow in K3.");
    Ok(())
}
