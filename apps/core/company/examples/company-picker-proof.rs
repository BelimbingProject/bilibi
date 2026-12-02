//! Proof for #593 against an explicitly disposable, migrated database: with
//! 300 companies and 150 people in the tenant, the company pages no longer
//! ship every company as a select, and the parent and related-party pickers
//! find any company or person by name: the 300th company becomes a parent
//! (on create and on the record page), and the 150th person, past the old
//! first page of 100, gets a relationship. Exits non-zero when a check
//! fails. Never point it at a shared database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-picker-proof --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_company::{CompanyService, CreateOutcome, NewCompany, SERVICE};
use bilibi_core::{
    agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID},
    person::{PersonInput, PersonKind, PersonService},
};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;
const COMPANIES: i64 = 300;
const PEOPLE: i64 = 150;
const CHANGE_PARENT: &str = "core.company.company.change_parent";

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl Agent<'_> {
    const NAME: &str = "Company parent walkthrough";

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

#[derive(Default)]
struct Checks {
    failed: usize,
}
impl Checks {
    fn check(&mut self, label: &str, passed: bool, detail: impl std::fmt::Debug) {
        if passed {
            println!("PASS {label}");
        } else {
            self.failed += 1;
            println!("FAIL {label}: {detail:?}");
        }
    }
}
async fn mount(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    operation: &'static str,
    path: HashMap<String, String>,
) -> Result<State, bilibi_database::Error> {
    pages
        .0
        .mount(PageRequest {
            db,
            operation,
            scope: Some(scope),
            path: &path,
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or(bilibi_database::Error::Internal)
}
async fn send(
    db: &mut Db,
    state: &mut State,
    scope: &Scope,
    credential: &str,
    event: Option<Value>,
) -> Result<String, bilibi_database::Error> {
    let input = match &event {
        Some(value) => LiveInput::Event(value),
        None => LiveInput::Refresh,
    };
    Ok(state
        .update(LiveRequest {
            db,
            scope,
            credential,
            input,
        })
        .await?
        .html)
}
/// How many of the seeded companies a page names.
fn listed(html: &str) -> usize {
    html.matches(">Picker Co ").count()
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35575")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let companies = app.services.get::<CompanyService>(SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let company_pages = app.services.get::<Pages>("core/company.pages")?;
    let relationship_pages = app
        .services
        .get::<Pages>("core/company.relationship_pages")?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let staff_login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let token = login.token.as_str();
    let manager = app.security.guard(db, token).await?;
    let staff = app.security.guard(db, &staff_login.token).await?;
    let tenant = manager.tenant();
    let client = bilibi_walkthrough_fixture::checking().await?;
    let client: &tokio_postgres::Client = &client;
    client.batch_execute("DELETE FROM company_relationships WHERE source_organisation_id IN (SELECT id FROM companies WHERE code LIKE 'picker\\_%'); UPDATE companies SET parent_id=NULL WHERE code LIKE 'picker\\_%'; DELETE FROM companies WHERE code LIKE 'picker\\_%'; DELETE FROM persons WHERE code LIKE 'picker-person-%'").await?;
    let customer: i64 = client
        .query_one(
            "SELECT id FROM company_relationship_roles WHERE tenant_id=$1 AND code='customer'",
            &[&tenant],
        )
        .await?
        .get(0);

    println!("== a tenant with {COMPANIES} more companies and {PEOPLE} people");
    let source = match companies
        .create_company(
            db,
            &manager,
            &NewCompany {
                name: "Picker Source".into(),
                code: Some("picker_source".into()),
                ..NewCompany::default()
            },
        )
        .await?
    {
        CreateOutcome::Created(company) => company.id,
        CreateOutcome::Refused(errors) => return Err(format!("{errors:?}").into()),
    };
    client
        .execute(
            "INSERT INTO companies(tenant_id,name,status,code) SELECT $1,'Picker Co '||lpad(n::text,4,'0'),'active','picker_'||n FROM generate_series(1,$2::bigint) n",
            &[&tenant, &COMPANIES],
        )
        .await?;
    client
        .execute(
            "INSERT INTO persons(tenant_id,name,kind,code) SELECT $1,'Picker Person '||lpad(n::text,4,'0'),'human','picker-person-'||n FROM generate_series(1,$2::bigint) n",
            &[&tenant, &PEOPLE],
        )
        .await?;
    let company_id = |n: i64| async move {
        client
            .query_one(
                "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
                &[&tenant, &format!("picker_{n}")],
            )
            .await
            .map(|row| row.get::<_, i64>(0))
    };
    let mut checks = Checks::default();

    println!("== the company record page");
    let mut detail = mount(
        db,
        &company_pages,
        &manager,
        "detail",
        HashMap::from([("id".into(), source.to_string())]),
    )
    .await?;
    let html = send(db, &mut detail, &manager, token, None).await?;
    checks.check(
        "it names none of the other companies until asked",
        listed(&html) == 0,
        listed(&html),
    );
    send(
        db,
        &mut detail,
        &manager,
        token,
        Some(json!({"type":"change_parent"})),
    )
    .await?;
    let html = send(
        db,
        &mut detail,
        &manager,
        token,
        Some(json!({"type":"parent_search","parent[parent_search]":"Picker Co 0299"})),
    )
    .await;
    let parent = company_id(299).await?;
    checks.check(
        "searching the parent finds the 299th company",
        html.as_ref().is_ok_and(|html| {
            html.contains(&format!("data-value=\"company:{parent}\""))
                || html.contains(&format!("value=\"company:{parent}\""))
        }),
        html.as_ref().map(|html| listed(html)),
    );
    let picked = send(
        db,
        &mut detail,
        &manager,
        token,
        Some(json!({"type":"pick_parent","record":format!("company:{parent}")})),
    )
    .await;
    let saved: Option<i64> = client
        .query_one(
            "SELECT parent_id FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &source],
        )
        .await?
        .get(0);
    checks.check(
        "choosing it saves it as the parent",
        picked.is_ok() && saved == Some(parent),
        (picked.err(), saved),
    );

    println!("== AI Connect and browser parent parity");
    let ai_source = match companies
        .create_company(
            db,
            &manager,
            &NewCompany {
                name: "Picker AI Source".into(),
                code: Some("picker_ai_source".into()),
                ..NewCompany::default()
            },
        )
        .await?
    {
        CreateOutcome::Created(company) => company.id,
        CreateOutcome::Refused(errors) => return Err(format!("{errors:?}").into()),
    };
    let version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &ai_source],
        )
        .await?
        .get(0);
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;
    let set_parent = [PlannedOperation {
        key: CHANGE_PARENT.into(),
        input: json!({"company_id":ai_source,"version":version,"parent_id":parent}),
    }];
    let review = plans.preview(db, &agent, &set_parent).await?;
    checks.check(
        "AI Connect reviews the same parent change without switching workplace",
        review["valid"] == true
            && review["work_company_id"]
                == manager
                    .current_company()
                    .map(|id| id.get())
                    .unwrap_or_default(),
        &review,
    );
    let versions = client
        .query_one(
            "SELECT child.version, parent.version FROM companies child JOIN companies parent
             ON parent.tenant_id=child.tenant_id AND parent.id=child.parent_id
             WHERE child.tenant_id=$1 AND child.id=$2",
            &[&tenant, &source],
        )
        .await?;
    let child_version: i64 = versions.get(0);
    let parent_version: i64 = versions.get(1);
    let change_parent = |company_id: i64, version: i64, parent_id: Option<i64>| PlannedOperation {
        key: CHANGE_PARENT.into(),
        input: json!({"company_id":company_id,"version":version,"parent_id":parent_id}),
    };
    let cycle = plans
        .preview(
            db,
            &agent,
            &[
                set_parent[0].clone(),
                change_parent(parent, parent_version, Some(ai_source)),
            ],
        )
        .await?;
    let reversed = plans
        .preview(
            db,
            &agent,
            &[
                change_parent(source, child_version, None),
                change_parent(parent, parent_version, Some(source)),
            ],
        )
        .await?;
    checks.check(
        "ordered parent preview refuses a new cycle and accepts reversing a cleared link",
        cycle["valid"] == false && reversed["valid"] == true,
        (&cycle, &reversed),
    );
    let stale = plans
        .preview(
            db,
            &agent,
            &[
                set_parent[0].clone(),
                PlannedOperation {
                    key: "core.company.update".into(),
                    input: json!({"company_id":ai_source,"version":version,"fields":{"custom":[]}}),
                },
            ],
        )
        .await?;
    checks.check(
        "a field no-op cannot reuse the version consumed by a parent change",
        stale["valid"] == false,
        &stale,
    );

    let persons = app
        .services
        .get::<PersonService>(bilibi_core::person::SERVICE)?;
    let clerk_person = persons
        .create(
            db,
            &manager,
            &PersonInput {
                name: "Picker clerk".into(),
                kind: PersonKind::Human,
                email: None,
                phone: None,
            },
        )
        .await?;
    app.user
        .link_person(db, &manager, staff.user(), clerk_person.id)
        .await?;
    app.user
        .set_desk(db, &manager, ai_source, clerk_person.id.get(), true)
        .await?;
    let staff_login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let staff = app.security.guard(db, &staff_login.token).await?;
    let (clerk, clerk_scope) = Agent::connect(&access, db, &staff).await?;
    let clear_at_desk = [PlannedOperation {
        key: CHANGE_PARENT.into(),
        input: json!({"company_id":ai_source,"version":version,"parent_id":null}),
    }];
    let can_edit = plans.preview(db, &clerk, &clear_at_desk).await?;
    let no_parent_reach = plans.preview(db, &clerk, &set_parent).await?;
    checks.check(
        "the clerk can edit the child at their desk but cannot select the other company",
        can_edit["valid"] == true
            && can_edit["work_company_id"] == ai_source
            && no_parent_reach["valid"] == false,
        (&can_edit, &no_parent_reach),
    );

    let tenant_wide = "admin.company.tenant-wide.manage";
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed,reach) VALUES($1,$2,$3,true,'all')",
            &[&tenant, &staff.user(), &tenant_wide],
        )
        .await?;
    let approved = plans.preview(db, &clerk, &set_parent).await?;
    let mut blocker = bilibi_walkthrough_fixture::checking().await?;
    let held = blocker.transaction().await?;
    let blocker_pid: i32 = held
        .query_one(
            "SELECT pg_backend_pid() FROM companies WHERE tenant_id=$1 AND id=$2 FOR NO KEY UPDATE",
            &[&tenant, &parent],
        )
        .await?
        .get(0);
    let (refused, revoked) = tokio::join!(
        plans.commit(db, &clerk_scope, &clerk, &set_parent),
        async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let blocked: bool = client
                        .query_one(
                            "SELECT EXISTS (
                                SELECT 1 FROM pg_stat_activity WHERE $1=ANY(pg_blocking_pids(pid))
                            )",
                            &[&blocker_pid],
                        )
                        .await?
                        .get(0);
                    if blocked {
                        break Ok::<_, tokio_postgres::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await??;
            let count = client
                .execute(
                    "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
                    &[&tenant, &staff.user(), &tenant_wide],
                )
                .await?;
            held.rollback().await?;
            Ok::<_, Error>(count)
        },
    );
    let revoked = revoked?;
    let state = client
        .query_one(
            "SELECT parent_id, version, EXISTS (
                SELECT 1 FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='company'
                AND auditable_id=$3 AND old_values ? 'parent_id'
            ) FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &ai_source, &ai_source.to_string()],
        )
        .await?;
    let actual = (
        state.get::<_, Option<i64>>(0),
        state.get::<_, i64>(1),
        state.get::<_, bool>(2),
    );
    checks.check(
        "revoking candidate reach during the row lock wait refuses commit and preserves history",
        approved["valid"] == true
            && revoked == 1
            && matches!(
                refused,
                Err(bilibi_agent_api::Error::Backend(
                    bilibi_database::Error::Forbidden
                ))
            )
            && actual == (None, version, false),
        (&approved, refused, revoked, actual),
    );
    plans.commit(db, &agent_scope, &agent, &set_parent).await?;

    send(
        db,
        &mut detail,
        &manager,
        token,
        Some(json!({"type":"remove_parent"})),
    )
    .await?;
    let ai_version: i64 = client
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &ai_source],
        )
        .await?
        .get(0);
    let remove_parent = [PlannedOperation {
        key: CHANGE_PARENT.into(),
        input: json!({"company_id":ai_source,"version":ai_version,"parent_id":null}),
    }];
    let remove_review = plans.preview(db, &agent, &remove_parent).await?;
    checks.check(
        "AI Connect reviews parent removal",
        remove_review["valid"] == true,
        &remove_review,
    );
    plans
        .commit(db, &agent_scope, &agent, &remove_parent)
        .await?;
    for id in [source, ai_source] {
        let audit_id = id.to_string();
        let rows = client
            .query(
                "SELECT old_values,new_values FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='company' AND auditable_id=$2 AND old_values ? 'parent_id' ORDER BY id",
                &[&tenant, &audit_id],
            )
            .await?;
        checks.check(
            "browser and AI parent writes retain the same set/remove history",
            matches!(rows.as_slice(), [set, remove]
                if set.get::<_, Value>(0) == json!({"parent_id":null})
                    && set.get::<_, Value>(1) == json!({"parent_id":parent})
                    && remove.get::<_, Value>(0) == json!({"parent_id":parent})
                    && remove.get::<_, Value>(1) == json!({"parent_id":null})),
            (id, rows.len()),
        );
    }

    println!("== the create page");
    match mount(db, &company_pages, &manager, "create", HashMap::new()).await {
        Err(error) => checks.check("the create page opens", false, error),
        Ok(mut create) => {
            let html = send(db, &mut create, &manager, token, None).await?;
            checks.check(
                "it names none of the companies until asked",
                listed(&html) == 0,
                listed(&html),
            );
            let last = company_id(COMPANIES).await?;
            let form = |extra: Value| {
                let mut form = json!({"name":"Picker Child","status":"active","code":"picker_child","code_edited":true});
                for (key, value) in extra.as_object().into_iter().flatten() {
                    form[key] = value.clone();
                }
                form
            };
            let html = send(
                db,
                &mut create,
                &manager,
                token,
                Some(form(
                    json!({"type":"validate_company","parent[parent_search]":"Picker Co 0300"}),
                )),
            )
            .await;
            checks.check(
                "searching the parent finds the last company",
                html.as_ref()
                    .is_ok_and(|html| html.contains(&format!("company:{last}"))),
                html.as_ref().map(|html| listed(html)),
            );
            let _ = send(
                db,
                &mut create,
                &manager,
                token,
                Some(json!({"type":"pick_parent","record":format!("company:{last}")})),
            )
            .await;
            let created = send(
                db,
                &mut create,
                &manager,
                token,
                Some(form(json!({"type":"create_company"}))),
            )
            .await;
            let parent: Option<Option<i64>> = client
                .query_opt(
                    "SELECT parent_id FROM companies WHERE tenant_id=$1 AND code='picker_child'",
                    &[&tenant],
                )
                .await?
                .map(|row| row.get(0));
            checks.check(
                "the new company is created under it",
                parent == Some(Some(last)),
                (created.err(), parent),
            );
        }
    }

    println!("== Add Relationship on the relationships page");
    let mut links = mount(
        db,
        &relationship_pages,
        &manager,
        "company",
        HashMap::from([("id".into(), source.to_string())]),
    )
    .await?;
    send(db, &mut links, &manager, token, None).await?;
    let html = send(db, &mut links, &manager, token, Some(json!({"type":"new"}))).await?;
    checks.check(
        "the dialog names none of the companies until asked",
        listed(&html) == 0,
        listed(&html),
    );
    for (kind, label, target) in [
        ("organisation", "Picker Co 0250", company_id(250).await?),
        (
            "person",
            "Picker Person 0150",
            client
                .query_one(
                    "SELECT id FROM persons WHERE tenant_id=$1 AND code=$2",
                    &[&tenant, &format!("picker-person-{PEOPLE}")],
                )
                .await?
                .get::<_, i64>(0),
        ),
    ] {
        let record = format!(
            "{}:{target}",
            if kind == "person" {
                "person"
            } else {
                "company"
            }
        );
        let values = |event: &str, search: &str| json!({"type":event,"target_kind":kind,"relationship[party_search]":search,"role_id":customer.to_string(),"effective_from":"2026-01-01","effective_to":""});
        if kind == "person" {
            send(db, &mut links, &manager, token, Some(json!({"type":"new"}))).await?;
        }
        // The radio first, then the search.
        send(
            db,
            &mut links,
            &manager,
            token,
            Some(values("validate", "")),
        )
        .await?;
        let html = send(
            db,
            &mut links,
            &manager,
            token,
            Some(values("validate", label)),
        )
        .await;
        checks.check(
            &format!("searching finds {label}"),
            html.as_ref().is_ok_and(|html| html.contains(&record)),
            html.as_ref().err(),
        );
        let picked = send(
            db,
            &mut links,
            &manager,
            token,
            Some(json!({"type":"pick_party","record":record})),
        )
        .await;
        let saved = send(
            db,
            &mut links,
            &manager,
            token,
            Some(values("save_relationship", "")),
        )
        .await;
        let column = if kind == "person" {
            "target_person_id"
        } else {
            "target_organisation_id"
        };
        let exists: bool = client
            .query_one(
                &format!("SELECT EXISTS(SELECT 1 FROM company_relationships WHERE tenant_id=$1 AND source_organisation_id=$2 AND {column}=$3 AND role_id=$4)"),
                &[&tenant, &source, &target, &customer],
            )
            .await?
            .get(0);
        checks.check(
            &format!("choosing {label} and saving links it"),
            exists,
            (picked.err(), saved.err()),
        );
    }

    if checks.failed > 0 {
        return Err(format!("{} checks failed", checks.failed).into());
    }
    println!("All checks passed.");
    Ok(())
}
