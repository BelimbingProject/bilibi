//! Browser and AI Connect parity for Company creation and duplicate review.
//! Run only against a disposable database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-create-parity --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_company::{CompanyService, CreateOutcome, NewCompany, SERVICE};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, MutationBoundary};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Error = Box<dyn std::error::Error>;
type Pages = PageService<Scope, bilibi_database::Error>;
type State = Box<dyn LiveState<Scope, bilibi_database::Error>>;
const CREATE: &str = "core.company.create";
const REASON: &str = "Reviewed duplicate";
const ACTIVITIES: &str = r#"{"industry":"Manufacturing","source":[{"$ref":"registry.json"}]}"#;
const METADATA: &str = r#"{"tier":"gold","$ref":"1.id"}"#;

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl Agent<'_> {
    const NAME: &str = "Company create parity walkthrough";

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
struct Checks(usize);
impl Checks {
    fn check(&mut self, label: &str, passed: bool, detail: impl std::fmt::Debug) {
        if passed {
            println!("PASS {label}");
        } else {
            self.0 += 1;
            println!("FAIL {label}: {detail:?}");
        }
    }
}

async fn mount(db: &mut Db, pages: &Pages, scope: &Scope) -> Result<State, Error> {
    pages
        .0
        .mount(PageRequest {
            db,
            operation: "create",
            scope: Some(scope),
            path: &HashMap::new(),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or_else(|| bilibi_database::Error::Internal.into())
}

async fn send(
    db: &mut Db,
    state: &mut State,
    scope: &Scope,
    credential: &str,
    event: &Value,
) -> Result<LiveBody, Error> {
    Ok(state
        .update(LiveRequest {
            db,
            scope,
            credential,
            input: LiveInput::Event(event),
        })
        .await?)
}

fn confirm_button(page: &LiveBody) -> Result<Value, Error> {
    let key = page
        .html
        .split('<')
        .find(|tag| tag.contains("id=\"company-duplicate-confirm-confirm\""))
        .and_then(|tag| tag.split_once("data-value-key=\""))
        .and_then(|(_, attr)| attr.split('"').next())
        .ok_or("missing confirmation snapshot key")?;
    Ok(json!({"type":"confirm_create_anyway","key":key}))
}

async fn create_baseline(
    db: &mut Db,
    companies: &CompanyService,
    scope: &Scope,
    name: &str,
    code: &str,
    registration: &str,
) -> Result<i64, Error> {
    match companies
        .create_company(
            db,
            scope,
            &NewCompany {
                name: name.into(),
                code: Some(code.into()),
                registration_number: Some(registration.into()),
                ..NewCompany::default()
            },
        )
        .await?
    {
        CreateOutcome::Created(company) => Ok(company.id),
        CreateOutcome::Refused(errors) => Err(format!("baseline refused: {errors:?}").into()),
    }
}

async fn history(
    client: &tokio_postgres::Client,
    tenant: i64,
    id: i64,
) -> Result<Vec<(Value, Value)>, Error> {
    Ok(client
        .query(
            "SELECT old_values,new_values FROM base_audit_mutations
             WHERE tenant_id=$1 AND auditable_type='company' AND auditable_id=$2
             ORDER BY id",
            &[&tenant, &id.to_string()],
        )
        .await?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

fn same_create_history(
    rows: &[(Value, Value)],
    candidates: &[i64],
    activities: &Value,
    metadata: &Value,
) -> bool {
    matches!(rows, [(created_old, created_new), (context_old, context_new)]
        if created_old.is_null()
            && created_new["create_anyway"] == json!({"reason":REASON,"candidate_ids":candidates})
            && context_old == &json!({"metadata":null,"scope_activities":null})
            && context_new == &json!({"metadata":metadata,"scope_activities":activities}))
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
    let app = bilibi_web::App::new(&pool, "http://localhost:35576")?;
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let companies = app.services.get::<CompanyService>(SERVICE)?;
    let pages = app.services.get::<Pages>("core/company.pages")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let mut client = bilibi_walkthrough_fixture::checking().await?;
    client
        .execute(
            "DELETE FROM user_desks WHERE tenant_id=$1 AND user_id=$2",
            &[&1_i64, &1_i64],
        )
        .await?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &login.token).await?;
    let tenant = manager.tenant();
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let browser_registration = format!("BROWSER-{stamp}");
    let agent_registration = format!("AGENT-{stamp}");
    let browser_name = format!("Browser baseline {stamp}");
    let browser_baseline = create_baseline(
        db,
        &companies,
        &manager,
        &browser_name,
        &format!("browser_base_{stamp}"),
        &browser_registration,
    )
    .await?;
    let agent_baseline = create_baseline(
        db,
        &companies,
        &manager,
        &format!("Agent baseline {stamp}"),
        &format!("agent_base_{stamp}"),
        &agent_registration,
    )
    .await?;
    let mutations = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = app
        .services
        .get::<bilibi_settings::Settings>("base/settings.store")?;
    let mut tx = mutations
        .begin(&mut client, manager.mutation_context("company.create"))
        .await?;
    settings
        .put(
            &mut tx,
            &manager,
            bilibi_settings::Target::Tenant,
            "company.duplicates.on_create",
            json!("require_reason"),
        )
        .await?;
    tx.commit().await?;
    let mut checks = Checks::default();
    let (agent, agent_scope) = Agent::connect(&access, db, &manager).await?;
    checks.check(
        "the browser and AI create walkthroughs use a member without a desk",
        manager.current_company().is_none() && agent_scope.current_company().is_none(),
        (manager.current_company(), agent_scope.current_company()),
    );

    let mut parent_page = mount(db, &pages, &manager).await?;
    send(
        db,
        &mut parent_page,
        &manager,
        &login.token,
        &json!({"type":"pick_parent","record":format!("company:{browser_baseline}")}),
    )
    .await?;
    let parent_caps = vec![
        bilibi_company::LIST,
        bilibi_company::VIEW,
        bilibi_company::TENANT_WIDE,
    ];
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         SELECT $1,$2,capability,false FROM unnest($3::text[]) AS capability
         ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&tenant, &manager.user(), &parent_caps],
        )
        .await?;
    let mut parent_create = [PlannedOperation {
        key: CREATE.into(),
        input: json!({"name":format!("Parent reach proof {stamp}"),"parent_id":browser_baseline}),
    }];
    let hidden_parent = plans.preview(db, &agent, &parent_create).await?;
    parent_create[0].input["parent_id"] = json!(i64::MAX);
    let absent_parent = plans.preview(db, &agent, &parent_create).await?;
    checks.check(
        "AI preview refuses an existing or absent parent outside the member's reach",
        [&hidden_parent, &absent_parent].into_iter().all(|plan| {
            plan["valid"] == false
                && plan["results"][0]["error"]
                    == json!({
                        "code":"invalid_input","fields":{"parent_id":[bilibi_ui::forbidden("add a company under this one")]}
                    })
        }),
        (&hidden_parent, &absent_parent),
    );
    let refused_parent = send(
        db,
        &mut parent_page,
        &manager,
        &login.token,
        &json!({"type":"create_company","name":"Keep this draft"}),
    )
    .await?;
    checks.check(
        "losing parent reach keeps the create draft open with a parent error",
        refused_parent.redirect.is_none()
            && refused_parent.html.as_str().contains("Keep this draft")
            && refused_parent
                .html
                .as_str()
                .contains("You do not have permission to add a company under this one."),
        refused_parent.redirect,
    );
    client
        .execute(
            "DELETE FROM principal_capabilities
         WHERE tenant_id=$1 AND user_id=$2 AND capability=ANY($3::text[])",
            &[&tenant, &manager.user(), &parent_caps],
        )
        .await?;
    parent_create[0].input["parent_id"] = json!(browser_baseline);
    let writer = client.transaction().await?;
    writer
        .query_one(
            "SELECT id FROM tenants WHERE id=$1 FOR NO KEY UPDATE",
            &[&tenant],
        )
        .await?;
    let reachable_parent = tokio::time::timeout(
        Duration::from_secs(3),
        plans.preview(db, &agent, &parent_create),
    )
    .await??;
    writer.rollback().await?;
    checks.check(
        "tenant-wide Company reach permits the same parent",
        reachable_parent["valid"] == true,
        reachable_parent,
    );

    println!("== browser duplicate confirmation");
    let mut page = mount(db, &pages, &manager).await?;
    let initial = page
        .update(LiveRequest {
            db,
            scope: &manager,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    checks.check(
        "create form collapses secondary and additional-data folds by default",
        initial
            .html
            .contains(r#"<details id="company-create-more" data-hook="Fold" class="group">"#)
            && initial
                .html
                .contains(r#"<details id="company-create-data" data-hook="Fold" class="group">"#),
        (),
    );
    let bad_data = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &json!({"type":"create_company","name":"Fold check","scope_activities":"not-json"}),
    )
    .await?;
    checks.check(
        "validation error on folded field opens Additional data fold and matches summary anchor",
        bad_data.html.contains(
            r#"<details id="company-create-data" data-hook="Fold" open data-open class="group">"#,
        ) && bad_data
            .html
            .contains(r##"href="#company-scope-activities""##)
            && bad_data.html.contains(r#"id="company-scope-activities""#),
        (),
    );
    let mut page = mount(db, &pages, &manager).await?;
    let browser_form = json!({
        "name":format!("Browser reviewed {stamp}"),
        "code":format!("browser_new_{stamp}"),
        "code_edited":true,
        "registration_number":browser_registration,
        "scope_activities":ACTIVITIES,
        "metadata":METADATA,
    });
    let event = |kind: &str, intent: Option<&str>| {
        let mut event = browser_form.clone();
        event["type"] = json!(kind);
        if let Some(intent) = intent {
            event["intent"] = json!(intent);
        }
        event
    };
    let mut picker_page = mount(db, &pages, &manager).await?;
    let picker_review = send(
        db,
        &mut picker_page,
        &manager,
        &login.token,
        &event("create_company", Some("anyway")),
    )
    .await?;
    send(
        db,
        &mut picker_page,
        &manager,
        &login.token,
        &json!({"type":"pick_parent","record":format!("company:{agent_baseline}")}),
    )
    .await?;
    send(
        db,
        &mut picker_page,
        &manager,
        &login.token,
        &json!({"type":"duplicate_reason","reason":REASON}),
    )
    .await?;
    let picker_refusal = send(
        db,
        &mut picker_page,
        &manager,
        &login.token,
        &confirm_button(&picker_review)?,
    )
    .await?;
    let picker_saved = client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
            &[
                &tenant,
                &browser_form["code"]
                    .as_str()
                    .ok_or("missing browser code")?,
            ],
        )
        .await?;
    checks.check(
        "changing the parent after preview requires a new duplicate confirmation",
        picker_refusal.redirect.is_none()
            && picker_saved.is_none()
            && !picker_refusal
                .html
                .as_str()
                .contains("company-duplicate-confirm"),
        picker_refusal.redirect,
    );
    let parent_to_archive = create_baseline(
        db,
        &companies,
        &manager,
        "Harbor Rail",
        &format!("archive_parent_{stamp}"),
        &format!("PARENT-{stamp}"),
    )
    .await?;
    let mut archived_parent_page = mount(db, &pages, &manager).await?;
    send(
        db,
        &mut archived_parent_page,
        &manager,
        &login.token,
        &json!({"type":"pick_parent","record":format!("company:{parent_to_archive}")}),
    )
    .await?;
    let parent_review = send(
        db,
        &mut archived_parent_page,
        &manager,
        &login.token,
        &event("create_company", Some("anyway")),
    )
    .await?;
    send(
        db,
        &mut archived_parent_page,
        &manager,
        &login.token,
        &json!({"type":"duplicate_reason","reason":REASON}),
    )
    .await?;
    client
        .execute(
            "UPDATE companies SET status='archived' WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &parent_to_archive],
        )
        .await?;
    let parent_refusal = send(
        db,
        &mut archived_parent_page,
        &manager,
        &login.token,
        &confirm_button(&parent_review)?,
    )
    .await?;
    checks.check(
        "an archived parent closes the duplicate dialog and exposes the draft error",
        parent_review
            .html
            .as_str()
            .contains("company-duplicate-confirm")
            && parent_refusal.redirect.is_none()
            && !parent_refusal
                .html
                .as_str()
                .contains("company-duplicate-confirm")
            && parent_refusal
                .html
                .as_str()
                .contains("The parent company is archived.")
            && parent_refusal
                .html
                .as_str()
                .contains(&format!("Browser reviewed {stamp}")),
        parent_refusal.redirect,
    );
    send(
        db,
        &mut page,
        &manager,
        &login.token,
        &event("create_company", None),
    )
    .await?;
    let opened = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &event("create_company", Some("anyway")),
    )
    .await?;
    checks.check(
        "browser shows the seeded registration match",
        opened.html.as_str().contains(&browser_name),
        browser_baseline,
    );
    client
        .execute(
            "INSERT INTO field_restrictions (tenant_id,role_id,table_id,field_id,mode)
         SELECT tenant_id,id,'companies','registration_number','mask'
         FROM roles WHERE tenant_id=$1 AND name='manager'",
            &[&tenant],
        )
        .await?;
    let redrawn = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &json!({"type":"duplicate_reason","reason":REASON}),
    )
    .await?;
    checks.check(
        "a reason edit after field restriction hides the cached registration match",
        !redrawn.html.as_str().contains(&browser_name)
            && !redrawn.html.as_str().contains("company-duplicate-confirm"),
        redrawn.redirect,
    );
    client
        .execute(
            "DELETE FROM field_restrictions
         WHERE tenant_id=$1 AND table_id='companies' AND field_id='registration_number'
           AND role_id IN (SELECT id FROM roles WHERE tenant_id=$1 AND name='manager')",
            &[&tenant],
        )
        .await?;
    let before_list_revocation = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &event("create_company", Some("anyway")),
    )
    .await?;
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,false)
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=false",
            &[&tenant, &manager.user(), &bilibi_company::LIST],
        )
        .await?;
    let hidden = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &confirm_button(&before_list_revocation)?,
    )
    .await?;
    checks.check(
        "a refused confirmation after List revocation hides the old match",
        hidden.redirect.is_none() && !hidden.html.as_str().contains(&browser_name),
        hidden.redirect,
    );
    let mut hidden_input = [PlannedOperation {
        key: CREATE.into(),
        input: json!({
            "name":format!("Hidden match {stamp}"),
            "registration_number":browser_registration,
            "create_anyway":{"candidate_ids":[browser_baseline],"reason":REASON}
        }),
    }];
    let rejected = plans.preview(db, &agent, &hidden_input).await?;
    hidden_input[0].input["create_anyway"]["candidate_ids"] = json!([]);
    let reason_only = plans.preview(db, &agent, &hidden_input).await?;
    checks.check(
        "AI preview accepts only a reason when List access is revoked",
        rejected["results"][0]["error"]["fields"]["create_anyway"].is_array()
            && reason_only["valid"] == true
            && reason_only["results"][0]["preview"]["result"]["duplicates_likely"] == true
            && reason_only["results"][0]["preview"]["result"]["duplicate_candidates"].is_null(),
        (rejected, reason_only),
    );
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::LIST],
        )
        .await?;
    let before_late_match = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &event("create_company", Some("anyway")),
    )
    .await?;

    let late_name = format!("Late match {stamp}");
    let late_create = [PlannedOperation {
        key: CREATE.into(),
        input: json!({
            "name":late_name,
            "code":format!("late_match_{stamp}"),
            "registration_number":browser_registration,
            "create_anyway":{"candidate_ids":[browser_baseline],"reason":REASON}
        }),
    }];
    let late = plans.commit(db, &agent_scope, &agent, &late_create).await?;
    let late_id = late["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("missing late Company ID")?;
    let late_history = history(&client, tenant, late_id).await?;
    checks.check(
        "creating without structured fields records only the insert",
        matches!(late_history.as_slice(), [(old, new)]
            if old.is_null() && new["create_anyway"]["candidate_ids"] == json!([browser_baseline])),
        late_history,
    );
    send(
        db,
        &mut page,
        &manager,
        &login.token,
        &json!({"type":"duplicate_reason","reason":REASON}),
    )
    .await?;
    let stale_click = confirm_button(&before_late_match)?;
    let refreshed = send(db, &mut page, &manager, &login.token, &stale_click).await?;
    let queued = send(db, &mut page, &manager, &login.token, &stale_click).await?;
    let premature = client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
            &[&tenant, &format!("browser_new_{stamp}")],
        )
        .await?;
    checks.check(
        "a queued click cannot confirm a refreshed candidate set",
        queued.redirect.is_none() && premature.is_none(),
        (queued.redirect, premature),
    );
    checks.check(
        "a refused stale confirmation shows the current registration matches",
        refreshed.redirect.is_none()
            && refreshed.html.as_str().contains(&browser_name)
            && refreshed.html.as_str().contains(&late_name),
        &refreshed.redirect,
    );
    let browser_result = send(
        db,
        &mut page,
        &manager,
        &login.token,
        &confirm_button(&refreshed)?,
    )
    .await?;
    let browser_id: i64 = client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
            &[&tenant, &format!("browser_new_{stamp}")],
        )
        .await?
        .ok_or_else(|| format!("browser create missing: {:?}", browser_result.notice))?
        .get(0);
    checks.check(
        "browser duplicate confirmation creates through the Company operation",
        browser_result.redirect == Some(format!("/companies/{browser_id}")),
        (&browser_result.redirect, browser_id, browser_baseline),
    );

    println!("== AI Connect duplicate confirmation");
    let activities: Value = serde_json::from_str(ACTIVITIES)?;
    let metadata: Value = serde_json::from_str(METADATA)?;
    let mut ai_input = json!({
        "name":format!("Agent reviewed {stamp}"),
        "code":format!("agent_new_{stamp}"),
        "registration_number":agent_registration,
        "scope_activities":activities,
        "metadata":metadata,
    });
    let first = [PlannedOperation {
        key: CREATE.into(),
        input: ai_input.clone(),
    }];
    let preview = plans.preview(db, &agent, &first).await?;
    let candidates = preview["results"][0]["preview"]["result"]["duplicate_candidates"]
        .as_array()
        .ok_or("missing duplicate candidates")?
        .iter()
        .filter_map(|candidate| candidate["id"].as_i64())
        .collect::<Vec<_>>();
    checks.check(
        "AI preview names the exact match and requests confirmation",
        candidates == [agent_baseline]
            && preview["results"][0]["preview"]["result"]["duplicate_confirmation_required"]
                == true,
        candidates,
    );
    let refused = plans.commit(db, &agent_scope, &agent, &first).await;
    checks.check(
        "AI cannot commit a duplicate without an override under require_reason",
        matches!(&refused, Err(bilibi_agent_api::Error::InvalidInput(fields))
            if fields.contains_key("create_anyway")),
        refused,
    );
    ai_input["create_anyway"] = json!({"candidate_ids":[agent_baseline],"reason":REASON});
    let operation = [PlannedOperation {
        key: CREATE.into(),
        input: ai_input,
    }];
    let reviewed = plans.preview(db, &agent, &operation).await?;
    checks.check(
        "AI Connect can approve after reviewing the required override",
        reviewed["valid"] == true
            && reviewed["results"][0]["preview"]["result"]["duplicate_confirmation_required"]
                == false
            && reviewed["results"][0]["preview"]["result"]["create_anyway"]
                == json!({"candidate_ids":[agent_baseline],"reason":REASON}),
        &reviewed,
    );
    let committed = plans.commit(db, &agent_scope, &agent, &operation).await?;
    let agent_id = committed["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or("missing created Company ID")?;

    let browser_history = history(&client, tenant, browser_id).await?;
    let agent_history = history(&client, tenant, agent_id).await?;
    for id in [browser_id, agent_id] {
        let stored = client
            .query_one(
                "SELECT scope_activities,metadata FROM companies WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id],
            )
            .await?;
        let stored: (Value, Value) = (stored.get(0), stored.get(1));
        checks.check(
            "the company stores each literal structured value in its own field",
            stored.0 == activities && stored.1 == metadata,
            (id, stored),
        );
    }
    checks.check(
        "each history records the reviewed IDs, reason and structured values",
        same_create_history(
            &browser_history,
            &[browser_baseline, late_id],
            &activities,
            &metadata,
        ) && same_create_history(&agent_history, &[agent_baseline], &activities, &metadata),
        (&browser_history, &agent_history),
    );

    let vanished_registration = format!("VANISHED-{stamp}");
    let vanished_id = create_baseline(
        db,
        &companies,
        &manager,
        "Tiger Textiles",
        &format!("vanished_{stamp}"),
        &vanished_registration,
    )
    .await?;
    for (can_list, grant_list) in [(true, false), (false, false), (false, true)] {
        if !can_list {
            client
                .execute(
                    "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
                 VALUES($1,$2,$3,false)",
                    &[&tenant, &manager.user(), &bilibi_company::LIST],
                )
                .await?;
            client
                .execute(
                    "UPDATE companies SET registration_number=$3 WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &vanished_id, &vanished_registration],
                )
                .await?;
        }
        let code = format!("zephyr_dairy_{can_list}_{grant_list}_{stamp}");
        let mut vanished_page = mount(db, &pages, &manager).await?;
        let opened = send(
            db,
            &mut vanished_page,
            &manager,
            &login.token,
            &json!({"type":"create_company","intent":"anyway","name":"Zephyr Dairy",
                "registration_number":vanished_registration,"code":code,"code_edited":true}),
        )
        .await?;
        send(
            db,
            &mut vanished_page,
            &manager,
            &login.token,
            &json!({"type":"duplicate_reason","reason":REASON}),
        )
        .await?;
        let ids = if can_list {
            vec![vanished_id]
        } else {
            Vec::new()
        };
        let mut override_plan = [PlannedOperation {
            key: CREATE.into(),
            input: json!({"name":"Zephyr Dairy","code":code,"registration_number":vanished_registration,
                "create_anyway":{"candidate_ids":ids,"reason":"Separate\0entities"}}),
        }];
        let bad_reason = plans.preview(db, &agent, &override_plan).await?;
        checks.check(
            "a NUL in the override reason is refused before approval",
            bad_reason["results"][0]["error"]["fields"]["create_anyway"]
                == json!(["The reason must not contain a NUL character."]),
            (can_list, bad_reason),
        );
        override_plan[0].input["create_anyway"]["reason"] = json!(REASON);
        client
            .execute(
                "UPDATE companies SET registration_number=NULL WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &vanished_id],
            )
            .await?;
        if grant_list {
            client.execute(
                "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
                &[&tenant, &manager.user(), &bilibi_company::LIST],
            ).await?;
        }
        let vanished = send(
            db,
            &mut vanished_page,
            &manager,
            &login.token,
            &confirm_button(&opened)?,
        )
        .await?;
        let preview = plans.preview(db, &agent, &override_plan).await?;
        let commit = plans.commit(db, &agent_scope, &agent, &override_plan).await;
        let created = client
            .query_opt(
                "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
                &[&tenant, &code],
            )
            .await?;
        checks.check(
            "when the last match disappears both doors refuse and save nothing",
            opened.html.as_str().contains("company-duplicate-confirm")
                && opened.html.as_str().contains("Tiger Textiles") == can_list
                && vanished.redirect.is_none()
                && !vanished.html.as_str().contains("company-duplicate-confirm")
                && !vanished.html.as_str().contains("Tiger Textiles")
                && preview["valid"] == false
                && preview["results"][0]["error"]["fields"]["create_anyway"].is_array()
                && matches!(&commit, Err(bilibi_agent_api::Error::InvalidInput(fields))
                    if fields.contains_key("create_anyway"))
                && created.is_none(),
            (
                can_list,
                grant_list,
                vanished.redirect,
                preview,
                commit,
                created,
            ),
        );
        if !can_list && !grant_list {
            client.execute(
                "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
                &[&tenant, &manager.user(), &bilibi_company::LIST],
            ).await?;
        }
    }

    let mut tx = mutations
        .begin(&mut client, manager.mutation_context("company.create"))
        .await?;
    settings
        .put(
            &mut tx,
            &manager,
            bilibi_settings::Target::Tenant,
            "company.duplicates.on_create",
            json!("suggest"),
        )
        .await?;
    tx.commit().await?;
    let mut suggested = [PlannedOperation {
        key: CREATE.into(),
        input: json!({
            "name": format!("Suggested match {stamp}"),
            "registration_number": agent_registration,
            "create_anyway":{"candidate_ids":[],"reason":REASON}
        }),
    }];
    for field in ["metadata", "scope_activities"] {
        suggested[0].input[field] = Value::Null;
        let rejected = plans.preview(db, &agent, &suggested).await?;
        checks.check(
            "explicit null is refused as a structured create value",
            rejected["results"][0]["error"]["fields"][field].is_array(),
            (&field, rejected),
        );
        for invalid in [
            json!({"outer":[{"note":"A\0B"}]}),
            json!({"outer":[{"A\0B":"note"}]}),
        ] {
            suggested[0].input[field] = invalid;
            let rejected = plans.preview(db, &agent, &suggested).await?;
            checks.check(
                "a nested NUL key or value is refused before approval",
                rejected["results"][0]["error"]["fields"][field]
                    == json!(["must not contain a NUL character"]),
                (&field, rejected),
            );
        }
        suggested[0]
            .input
            .as_object_mut()
            .ok_or("expected a create object")?
            .remove(field);
    }
    let suggested_preview = plans.preview(db, &agent, &suggested).await?;
    let suggested_commit = plans.commit(db, &agent_scope, &agent, &suggested).await?;
    checks.check(
        "suggest mode accepts an override without IDs even when a match exists",
        suggested_preview["valid"] == true
            && suggested_preview["results"][0]["preview"]["result"]["duplicates_likely"] == true
            && suggested_commit["results"][0]["result"]["result"]["record"]["id"].is_i64(),
        (suggested_preview, suggested_commit),
    );
    let stale_code = format!("suggested_stale_{stamp}");
    let stale_override = [PlannedOperation {
        key: CREATE.into(),
        input: json!({"name":"Zephyr Dairy","code":stale_code,"registration_number":vanished_registration,
            "create_anyway":{"candidate_ids":[vanished_id],"reason":REASON}}),
    }];
    let preview = plans.preview(db, &agent, &stale_override).await?;
    let commit = plans
        .commit(db, &agent_scope, &agent, &stale_override)
        .await;
    let wrote = client
        .query_opt(
            "SELECT id FROM companies WHERE tenant_id=$1 AND code=$2",
            &[&tenant, &stale_code],
        )
        .await?
        .is_some();
    checks.check(
        "suggest mode refuses a vanished candidate at preview and commit",
        preview["results"][0]["error"]["fields"]["create_anyway"].is_array()
            && matches!(&commit, Err(bilibi_agent_api::Error::InvalidInput(fields))
                if fields.contains_key("create_anyway"))
            && !wrote,
        (preview, commit, wrote),
    );

    println!("== live permission refusal");
    let mut denied_page = mount(db, &pages, &manager).await?;
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES($1,$2,$3,false)",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;
    let denied_operation = [PlannedOperation {
        key: CREATE.into(),
        input: json!({
            "name":format!("Denied agent {stamp}"),
            "code":format!("denied_agent_{stamp}"),
        }),
    }];
    let denied_preview = plans.preview(db, &agent, &denied_operation).await?;
    let denied_commit = plans
        .commit(db, &agent_scope, &agent, &denied_operation)
        .await;
    let denied_browser = send(
        db,
        &mut denied_page,
        &manager,
        &login.token,
        &json!({
            "type":"create_company",
            "name":format!("Denied browser {stamp}"),
            "code":format!("denied_browser_{stamp}"),
            "code_edited":true,
        }),
    )
    .await?;
    let denied_count: i64 = client
        .query_one(
            "SELECT count(*) FROM companies WHERE tenant_id=$1 AND code IN ($2,$3)",
            &[
                &tenant,
                &format!("denied_agent_{stamp}"),
                &format!("denied_browser_{stamp}"),
            ],
        )
        .await?
        .get(0);
    checks.check(
        "browser and AI recheck a live Company create denial",
        denied_preview["valid"] == false
            && denied_preview["results"][0]["error"]["code"] == "missing_capability"
            && matches!(&denied_commit, Err(bilibi_agent_api::Error::PlanRejected(results))
                if results[0]["error"]["code"] == "missing_capability")
            && denied_browser.redirect.as_deref() == Some("/companies")
            && denied_browser
                .flash
                .as_ref()
                .is_some_and(|(_, message)| message.contains("permission"))
            && denied_count == 0,
        (
            denied_preview,
            denied_commit,
            denied_browser.redirect,
            denied_browser.flash,
            denied_count,
        ),
    );
    client
        .execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=$1 AND user_id=$2 AND capability=$3",
            &[&tenant, &manager.user(), &bilibi_company::CREATE],
        )
        .await?;

    println!("== edited Company review through the browser bridge");
    client
        .execute(
            "UPDATE core_agent_connections SET permission_level='skip_review'
         WHERE id=$1 AND tenant_id=$2",
            &[&agent.claims.connection, &tenant],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES($1,$2,$3)",
            &[&tenant, &1_i64, &1_i64],
        )
        .await?;
    let review_scope = access.seal(db, &agent.claims, Agent::NAME, None).await?;
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let reviews = app
        .services
        .get::<bilibi_agent_api::Reviews>("base/agent_api.reviews")?;
    let step_up = app
        .services
        .get::<bilibi_base::step_up::StepUp>(bilibi_base::step_up::SERVICE)?;
    let session = || bilibi_agent_api::mcp::Session {
        scope: &review_scope,
        authority: &agent,
        step_up: &step_up,
        reviews: &reviews,
        chat: None,
    };
    let tool = |name: &str, arguments: Value| {
        json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments},
        })
    };
    let decimal = json!({"name":format!("Decimal review {stamp}"),
        "metadata":{"rate":1.0},"scope_activities":{"rate":1.0}});
    let request = tool("review_entries", json!({"key":CREATE,"entries":[decimal]}));
    let bilibi_agent_api::mcp::Outcome::Reply(opened_decimal) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing decimal review".into());
    };
    let decimal_id = opened_decimal["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("missing decimal review ID")?;
    let mut equivalent = decimal;
    for field in ["metadata", "scope_activities"] {
        let mut changed = equivalent.clone();
        changed[field]["rate"] = json!(2);
        let request = tool(
            "commit",
            json!({"review_id":decimal_id,
            "operations":[{"key":CREATE,"input":changed}]}),
        );
        let bilibi_agent_api::mcp::Outcome::Reply(refusal) =
            bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
        else {
            return Err("missing changed decimal refusal".into());
        };
        checks.check(
            "a changed number cannot be saved inline under the existing review",
            refusal["result"]["structuredContent"]["error"] == "forbidden",
            (field, refusal),
        );
        equivalent[field]["rate"] = json!(1);
    }
    let request = tool(
        "commit",
        json!({"review_id":decimal_id,
        "operations":[{"key":CREATE,"input":equivalent}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(saved_decimal) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing equivalent decimal commit".into());
    };
    checks.check(
        "equivalent numbers in both structured fields can be saved inline",
        saved_decimal["result"]["structuredContent"]["results"][0]["result"]["result"]["record"]
            ["id"]
            .is_i64(),
        saved_decimal,
    );
    let contact_caps = vec![
        "admin.affiliation.create",
        "admin.person.create",
        "core.document.manage",
        bilibi_company::TENANT_WIDE,
    ];
    client
        .execute(
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
         SELECT $1,$2,capability,true FROM unnest($3::text[]) AS capability
         ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[&tenant, &manager.user(), &contact_caps],
        )
        .await?;
    let first = json!({"key":CREATE,"input":{
        "name":format!("Reviewed Employer {stamp}"),"legal_name":"Held Legal Name"
    }});
    let second = json!({"key":CREATE,"input":{"name":format!("Alternate Organisation {stamp}")}});
    let contact = json!({"key":"core.affiliation.contact.create","input":{
        "name":format!("Reviewed Contact {stamp}"),"organisation_id":{"$ref":"1.id"},"title":""
    }});
    let request = tool(
        "review_entries",
        json!({"operations":[first,second,contact]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(opened_linked) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing linked Company review".into());
    };
    let linked_id = opened_linked["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or_else(|| format!("missing linked review ID: {opened_linked}"))?;
    checks.check(
        "the card opens with the optional affiliation title intact",
        opened_linked["result"]["structuredContent"]["operations"][2] == contact,
        &opened_linked,
    );
    for operations in [json!([second, contact]), json!([second, first, contact])] {
        let request = tool(
            "commit",
            json!({"review_id":linked_id,"operations":operations}),
        );
        let bilibi_agent_api::mcp::Outcome::Reply(refusal) =
            bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
        else {
            return Err("missing linked Company refusal".into());
        };
        checks.check(
            "inline approval refuses a linked payload that changes the affiliation target",
            refusal["result"]["structuredContent"]["error"] == "forbidden",
            refusal,
        );
    }
    let request = tool(
        "commit",
        json!({"review_id":linked_id,"operations":[first,second,contact]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(saved_linked) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing ordered linked Company commit".into());
    };
    let results = &saved_linked["result"]["structuredContent"]["results"];
    let employer = &results[0]["result"]["result"]["record"];
    let employer_id = employer["id"]
        .as_i64()
        .ok_or_else(|| format!("missing employer: {saved_linked}"))?;
    let employer_version = employer["version"]
        .as_i64()
        .ok_or("missing employer version")?;
    checks.check(
        "the original linked order affiliates the contact with the reviewed employer",
        results[2]["result"]["result"]["affiliation"]["organisation_id"] == employer_id
            && results[2]["result"]["result"]["affiliation"]["dates"]["effective_from"].is_null()
            && results[2]["result"]["result"]["affiliation"]["dates"]["effective_to"].is_null(),
        &saved_linked,
    );
    let request = tool(
        "review_entries",
        json!({"operations":[
            {"key":CREATE,"input":{"name":format!("Dated Review {stamp}")}},
            {"key":"core.address.company.create_and_attach","input":{
                "company_id":{"$ref":"1.id"},"address":{"line1":"12 Example Street"},
                "attachment":{"dates":{"effective_from":"","effective_to":" "}}
            }},
            {"key":"core.company.relationship.assign","input":{
                "source_organisation_id":employer_id,"target_kind":"organisation",
                "target_id":{"$ref":"1.id"},"role_id":1,"effective_from":"2027-01-01","effective_to":""
            }},
            {"key":"core.document.create","input":{
                "name":"Document with an invalid publication date","source":"external",
                "external_url":"https://example.test/document","publish_date":" ","expires_on":" "
            }},
            {"key":"core.company.relationship.update","input":{
                "relationship_id":1,"version":1,"effective_from":"2027-01-01","effective_to":" "
            }},
            {"key":"core.affiliation.contact.create","input":{
                "name":format!("Dated Contact {stamp}"),"organisation_id":{"$ref":"1.id"},
                "effective_from":"","effective_to":" "
            }}
        ]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(dated_review) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing linked address and relationship review".into());
    };
    let steps = &dated_review["result"]["structuredContent"]["operations"];
    checks.check(
        "a linked Company create does not rewrite its dependent steps' date inputs",
        steps[1]["input"]["attachment"]["dates"] == json!({"effective_from":"","effective_to":" "})
            && steps[1]["input"]["company_id"] == json!({"$ref":"1.id"})
            && steps[2]["input"]["effective_from"] == "2027-01-01"
            && steps[2]["input"]["effective_to"] == ""
            && steps[5]["input"]["effective_from"] == ""
            && steps[5]["input"]["effective_to"] == " ",
        &dated_review,
    );
    checks.check(
        "a linked Company create does not rewrite unrelated document or relationship dates",
        steps[3]["input"]["publish_date"] == " "
            && steps[3]["input"]["expires_on"] == " "
            && steps[4]["input"]["effective_from"] == "2027-01-01"
            && steps[4]["input"]["effective_to"] == " ",
        &dated_review,
    );
    let person = json!({"key":"core.person.create","input":{
        "name":format!("Ordinary linked review {stamp}"),"kind":"human"
    }});
    let mut affiliation = json!({"key":"core.affiliation.create","input":{
        "person_id":{"$ref":"1.id"},"organisation_id":employer_id,
        "title":"Assistant","effective_to":" "
    }});
    let ordinary_review = tool("review_entries", json!({"operations":[person,affiliation]}));
    let bilibi_agent_api::mcp::Outcome::Reply(ordinary_review) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &ordinary_review)
            .await
    else {
        return Err("missing ordinary linked review".into());
    };
    let ordinary_card = &ordinary_review["result"]["structuredContent"];
    let ordinary_id = ordinary_card["review_id"]
        .as_str()
        .ok_or_else(|| format!("missing ordinary review ID: {ordinary_review}"))?;
    checks.check(
        "an ordinary linked review retains a blank affiliation date in its original draft",
        ordinary_card["operations"][1]["input"]["effective_to"] == " ",
        ordinary_card,
    );
    affiliation["input"]["effective_to"] = json!("2027-01-01");
    affiliation["input"]["title"] = json!("Director");
    let request = tool(
        "commit",
        json!({"review_id":ordinary_id,"operations":[person,affiliation]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(ordinary_commit) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing ordinary linked commit".into());
    };
    let saved = &ordinary_commit["result"]["structuredContent"]["results"];
    checks.check(
        "an edited ordinary linked approval saves the title and links the newly created person",
        saved[0]["result"]["result"]["id"].is_i64()
            && saved[1]["result"]["result"]["person_id"] == saved[0]["result"]["result"]["id"]
            && saved[1]["result"]["result"]["title"] == "Director"
            && saved[1]["result"]["result"]["dates"]["effective_to"] == "2027-01-01",
        ordinary_commit,
    );
    let request = tool(
        "review_entries",
        json!({"key":CREATE,"entries":[{
            "name":"Invalid review draft","metadata":{"nested":[{"a\0b":true}]},
            "scope_activities":{"name":"a\0b"},
            "create_anyway":{"reason":"a\0b","candidate_ids":[]}
        }]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(nul_reply) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing NUL review-draft response".into());
    };
    let fields = &nul_reply["result"]["structuredContent"]["fields"];
    checks.check(
        "opening a review refuses NULs in either structured field or the reason before storage",
        ["metadata", "scope_activities", "create_anyway"]
            .iter()
            .all(|field| fields[*field].is_array()),
        &nul_reply,
    );
    let draft = json!({
        "name":format!("Browser approved {stamp}"),"registration_number":agent_registration,
        "code":format!("browser_approved_{stamp}"),"metadata":{"remove":"before approval"},
    });
    let renamed = format!("Renamed Employer {stamp}");
    let update = json!({"key":"core.company.update","input":{
        "company_id":employer_id,"version":employer_version,
        "fields":{"name":renamed,"legal_name":""}
    }});
    let request = tool(
        "review_entries",
        json!({"operations":[{"key":CREATE,"input":draft},update]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(opened_review) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing opened review".into());
    };
    let review_id = opened_review["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("missing browser review ID")?;
    let companion_only = tool(
        "commit",
        json!({"review_id":review_id,"operations":[update]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(companion_only) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &companion_only)
            .await
    else {
        return Err("missing companion-only approval response".into());
    };
    checks.check(
        "a linked review cannot fall back to saving its standalone Company update",
        companion_only["result"]["structuredContent"]["error"] == "forbidden",
        companion_only,
    );
    let mut edited = draft;
    edited
        .as_object_mut()
        .ok_or("expected review draft object")?
        .remove("metadata");
    edited["create_anyway"] = json!({"reason":REASON,"candidate_ids":[agent_baseline]});
    let checked_operations = json!([{"key":CREATE,"input":edited},update]);
    let request = tool(
        "commit",
        json!({"review_id":review_id,"operations":checked_operations}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(external) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing external commit response".into());
    };
    checks.check(
        "an edited external approval cannot fall back to a direct save",
        review_scope
            .agent()
            .is_some_and(|agent| agent.permission().skips_review())
            && external["result"]["structuredContent"]["error"] == "forbidden",
        external,
    );
    let browser_pages = app.services.get::<Pages>("core/agent.pages")?;
    let mut browser_review = browser_pages
        .0
        .mount(PageRequest {
            db,
            operation: "review",
            scope: Some(&manager),
            path: &HashMap::from([("review".into(), review_id.to_owned())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("could not mount trusted browser review")?;
    let plan = tool("plan", json!({"operations":checked_operations}));
    let preview = send(
        db,
        &mut browser_review,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":plan.to_string()}),
    )
    .await?;
    let plan = preview
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"]["result"]["structuredContent"])
        .ok_or("missing browser dry run")?;
    let changes = &plan["results"][1]["preview"]["result"]["changes"];
    checks.check(
        "the registered Company update previews clearing the held legal name",
        plan["valid"] == true
            && changes.as_array().is_some_and(|changes| {
                changes.contains(&json!({"field":"legal_name","from":"Held Legal Name","to":null}))
            }),
        plan,
    );
    let saved = send(
        db,
        &mut browser_review,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":request.to_string()}),
    )
    .await?;
    let receipt = saved
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"]["result"]["structuredContent"])
        .ok_or("missing browser review receipt")?;
    let saved_id = receipt["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or_else(|| format!("browser bridge did not commit: {receipt}"))?;
    let updated = client
        .query_one(
            "SELECT name,legal_name FROM companies WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &employer_id],
        )
        .await?;
    let facts: (String, Option<String>) = (updated.get(0), updated.get(1));
    checks.check(
        "the reviewed linked update saves the new name and clears the legal name",
        facts == (renamed, None),
        facts,
    );
    let audit = client
        .query_one(
            "SELECT agent_permission,trace_id,new_values FROM base_audit_mutations
         WHERE tenant_id=$1 AND auditable_type='company' AND auditable_id=$2 AND event='created'",
            &[&tenant, &saved_id.to_string()],
        )
        .await?;
    let (permission, trace, values): (Option<String>, Option<String>, Value) =
        (audit.get(0), audit.get(1), audit.get(2));
    checks.check(
        "the trusted bridge audits the edited Company write as reviewed",
        permission.is_none()
            && trace == Some(format!("review-{review_id}"))
            && values["create_anyway"] == json!({"reason":REASON,"candidate_ids":[agent_baseline]})
            && receipt["results"][0]["result"]["result"]["record"]["metadata"].is_null(),
        (permission, trace, values),
    );
    let request = tool(
        "review_outcome",
        json!({"review_id":review_id,"status":"saved",
            "outcome":{"final_rows":[0,1],"total":2,"excluded":0}}),
    );
    let completed = send(
        db,
        &mut browser_review,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":request.to_string()}),
    )
    .await?;
    let request = tool("review_status", json!({"review_id":review_id}));
    let bilibi_agent_api::mcp::Outcome::Reply(status) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing status for edited Company review".into());
    };
    checks.check(
        "completion and status both report an edited Company review as edited and saved",
        completed.events.iter().any(|(name, event)| {
            *name == "app-frame"
                && event["message"]["result"]["structuredContent"]["status"] == "edited_and_saved"
        }) && status["result"]["structuredContent"]["status"] == "edited_and_saved",
        status,
    );
    let unsafe_int = tool(
        "review_entries",
        json!({"key":CREATE,"entries":[{
            "name":format!("Unsafe Int {stamp}"),
            "metadata":{"big":9007199254740992_i64}
        }]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(unsafe_int_reply) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &unsafe_int).await
    else {
        return Err("missing unsafe integer review response".into());
    };
    checks.check(
        "opening a Company review rejects integers outside the IEEE 754 safe range",
        unsafe_int_reply["result"]["structuredContent"]["error"] == "invalid_input"
            && unsafe_int_reply["result"]["structuredContent"]["fields"]["metadata"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter()
                        .any(|m| m.as_str().is_some_and(|s| s.contains("9007199254740991")))
                }),
        &unsafe_int_reply,
    );
    let max_safe_plan = tool(
        "plan",
        json!({"operations":[{"key":CREATE,"input":{
            "name":format!("Safe Int {stamp}"),
            "metadata":{"big":9007199254740991_i64}
        }}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(max_safe_reply) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &max_safe_plan)
            .await
    else {
        return Err("missing max safe integer plan response".into());
    };
    checks.check(
        "planning accepts Company metadata integers within the IEEE 754 safe range",
        max_safe_reply["result"]["structuredContent"]["valid"] == true,
        &max_safe_reply,
    );
    let linked_company = json!({
        "name":format!("Linked Scoped {stamp}"),
        "code":format!("linked_scoped_{stamp}"),
        "metadata":{"n":1.0}
    });
    let linked_contact = json!({
        "name":format!("Scoped Contact {stamp}"),
        "organisation_id":{"$ref":"1.id"},
        "title":"Associate",
        "effective_from":"",
        "effective_to":" "
    });
    let scoped_review = tool(
        "review_entries",
        json!({"operations":[
            {"key":CREATE,"input":linked_company},
            {"key":"core.affiliation.contact.create","input":linked_contact}
        ]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(scoped_opened) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &scoped_review)
            .await
    else {
        return Err("missing scoped linked review response".into());
    };
    let scoped_id = scoped_opened["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("missing scoped linked review ID")?;
    let mut approved_company = linked_company.clone();
    approved_company["metadata"] = json!({"n": 1});
    let edited_companion_commit = tool(
        "commit",
        json!({"review_id":scoped_id,"operations":[
            {"key":CREATE,"input":approved_company},
            {"key":"core.affiliation.contact.create","input":{
                "name":format!("Scoped Contact {stamp}"),
                "organisation_id":{"$ref":"1.id"},
                "title":"Partner"
            }}
        ]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(scoped_commit) = bilibi_agent_api::mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(session()),
        &edited_companion_commit,
    )
    .await
    else {
        return Err("missing scoped companion commit response".into());
    };
    let scoped_results = &scoped_commit["result"]["structuredContent"]["results"];
    checks.check(
        "a linked review allows editing a companion step and pruning blank companion dates when Company is numerically unchanged",
        scoped_results[0]["result"]["result"]["record"]["id"].is_i64()
            && scoped_results[1]["result"]["result"]["affiliation"]["title"] == "Partner",
        &scoped_commit,
    );
    let batch_c0 =
        json!({"name":format!("Batch Zero {stamp}"),"code":format!("batch_zero_{stamp}")});
    let batch_c1 = json!({"name":format!("Batch One {stamp}"),"code":format!("batch_one_{stamp}")});
    let batch_review = tool(
        "review_entries",
        json!({"key":CREATE,"entries":[batch_c0.clone(),batch_c1.clone()]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(batch_opened) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &batch_review)
            .await
    else {
        return Err("missing multi-batch review response".into());
    };
    let batch_review_id = batch_opened["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("missing multi-batch review ID")?;
    let mut batch_page = browser_pages
        .0
        .mount(PageRequest {
            db,
            operation: "review",
            scope: Some(&manager),
            path: &HashMap::from([("review".into(), batch_review_id.to_owned())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("could not mount multi-batch browser review")?;
    let batch_0_commit = tool(
        "commit",
        json!({"review_id":batch_review_id,"review_rows":[0],"review_unchanged":[1],"operations":[{"key":CREATE,"input":batch_c0}]}),
    );
    let batch_0_saved = send(
        db,
        &mut batch_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":batch_0_commit.to_string()}),
    )
    .await?;
    let batch_0_receipt = batch_0_saved
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"]["result"]["structuredContent"])
        .ok_or("missing batch 0 browser receipt")?;
    let batch_0_id = batch_0_receipt["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or_else(|| format!("batch 0 did not commit: {batch_0_receipt}"))?;
    let replace_in_flight = tool(
        "review_entries",
        json!({"key":CREATE,"replaces":batch_review_id,"entries":[{"name":format!("Replacement {stamp}")}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(replace_refused) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &replace_in_flight)
            .await
    else {
        return Err("missing replace-in-flight response".into());
    };
    let review_row = client
        .query_one(
            "SELECT status,committed_batches,record_refs FROM base_agent_api_reviews WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &batch_review_id],
        )
        .await?;
    let (batch_status, committed_batches, record_refs): (String, Value, Value) =
        (review_row.get(0), review_row.get(1), review_row.get(2));
    checks.check(
        "replacing a partially saved review refuses the race and keeps committed batch progress intact",
        replace_refused["result"]["structuredContent"]["error"] == "invalid_input"
            && replace_refused["result"]["structuredContent"]["fields"]["replaces"].is_array()
            && batch_status == "open"
            && committed_batches.as_array().is_some_and(|b| b.len() == 1 && b[0]["rows"] == json!([0]))
            && record_refs[0]["step"] == 0 && record_refs[0]["kind"] == "company"
            && record_refs[0]["id"] == batch_0_id && record_refs[0]["workplace"]["tenant"] == tenant
            && committed_batches[0].get("results").is_none()
            && committed_batches[0].get("operations").is_none(),
        (replace_refused, batch_status, committed_batches, record_refs),
    );
    let replay_batch_0 = tool(
        "commit",
        json!({"review_id":batch_review_id,"review_rows":[0],"operations":[{"key":CREATE,"input":batch_c0}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(replay_refused) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &replay_batch_0)
            .await
    else {
        return Err("missing replay refusal response".into());
    };
    checks.check(
        "replaying an already committed batch row is refused",
        replay_refused["result"]["structuredContent"]["error"].is_string(),
        &replay_refused,
    );
    let mut reloaded_page = browser_pages
        .0
        .mount(PageRequest {
            db,
            operation: "review",
            scope: Some(&manager),
            path: &HashMap::from([("review".into(), batch_review_id.to_owned())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("could not reload partially saved review")?;
    let init_reply = send(
        db,
        &mut reloaded_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":json!({"jsonrpc":"2.0","method":"open","params":{}}).to_string()}),
    )
    .await?;
    let card_batches = init_reply
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"]["params"]["structuredContent"]);
    checks.check(
        "reloading a partially saved review hydrates its committed_batches into the browser card",
        card_batches.is_some_and(|card| {
            card["review_unchanged"] == json!([1])
                && card["committed_batches"]
                    .as_array()
                    .is_some_and(|arr| arr.len() == 1 && arr[0]["rows"] == json!([0]))
        }),
        &init_reply.events,
    );
    let batch_1_commit = tool(
        "commit",
        json!({"review_id":batch_review_id,"review_rows":[1],"operations":[{"key":CREATE,"input":batch_c1}]}),
    );
    let batch_1_saved = send(
        db,
        &mut reloaded_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":batch_1_commit.to_string()}),
    )
    .await?;
    let batch_1_receipt = batch_1_saved
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"]["result"]["structuredContent"])
        .ok_or("missing batch 1 browser receipt")?;
    checks.check(
        "the remaining batch saves cleanly after partial reload",
        batch_1_receipt["results"][0]["result"]["result"]["record"]["id"].is_i64(),
        batch_1_receipt,
    );
    let batch_done = tool(
        "review_outcome",
        json!({"review_id":batch_review_id,"status":"saved","outcome":{"final_rows":[0,1],"total":2,"excluded":0}}),
    );
    send(
        db,
        &mut reloaded_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":batch_done.to_string()}),
    )
    .await?;
    let cleared_batches: Value = client
        .query_one(
            "SELECT committed_batches FROM base_agent_api_reviews WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &batch_review_id],
        )
        .await?
        .get(0);
    checks.check(
        "completing a multi-batch review clears temporary committed_batches storage",
        cleared_batches == json!([]),
        cleared_batches,
    );
    let bad_candidates_plan = tool(
        "plan",
        json!({"operations":[{"key":CREATE,"input":{
            "name":format!("Agent baseline {stamp}"),
            "registration_number":agent_registration,
            "create_anyway":{"reason":"   ","candidate_ids":[999_999_999_i64]}
        }}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(bad_candidates_reply) =
        bilibi_agent_api::mcp::dispatch(
            db,
            &registry,
            &plans,
            Some(session()),
            &bad_candidates_plan,
        )
        .await
    else {
        return Err("missing bad-candidates plan response".into());
    };
    let bad_fields =
        &bad_candidates_reply["result"]["structuredContent"]["results"][0]["error"]["fields"];
    checks.check(
        "candidate validation runs before reason validation when both candidates and reason are invalid",
        bad_fields["create_anyway.candidate_ids"].is_array()
            || bad_fields["create_anyway"]
                .as_array()
                .is_some_and(|msgs| {
                    msgs.iter()
                        .any(|m| m.as_str().is_some_and(|s| s.contains("matching companies")))
                }),
        &bad_candidates_reply,
    );
    let bad_reason_plan = tool(
        "plan",
        json!({"operations":[{"key":CREATE,"input":{
            "name":format!("Agent baseline {stamp}"),
            "registration_number":agent_registration,
            "create_anyway":{"reason":"x".repeat(501),"candidate_ids":[agent_baseline]}
        }}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(bad_reason_reply) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &bad_reason_plan)
            .await
    else {
        return Err("missing bad-reason plan response".into());
    };
    let reason_fields =
        &bad_reason_reply["result"]["structuredContent"]["results"][0]["error"]["fields"];
    checks.check(
        "a reason-only error with valid live candidates leaves candidate_ids clean",
        reason_fields["create_anyway.reason"].is_array()
            && reason_fields["create_anyway.candidate_ids"].is_null(),
        &bad_reason_reply,
    );
    if checks.0 > 0 {
        return Err(format!("{} checks failed", checks.0).into());
    }
    println!("PASS all Company create parity checks");
    Ok(())
}
