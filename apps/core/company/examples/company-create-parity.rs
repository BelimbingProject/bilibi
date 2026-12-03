//! Browser and AI Connect parity for Company creation and duplicate review.
//! Run only against a disposable database.
//!
//! ```sh
//! BILIBI_COMPANY_DEMO=disposable cargo run -p bilibi-company --example company-create-parity --locked
//! ```
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_company::{CompanyService, CreateOutcome, NewCompany, SERVICE};
use bilibi_core::agent::{AgentAccess, AgentClaims, CLIENT_ID, Decision, OAuthError};
use bilibi_database::{Db, MutationBoundary};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveBody, LiveInput, LiveRequest, LiveState, PageRequest, PageService};
use serde_json::{Value, json};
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

fn authenticator_code(key: &str, offset: i64) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for character in key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
    {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(character.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&((now / 30 + offset) as u64).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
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
            "DELETE FROM user_desks WHERE tenant_id=$1 AND person_id=$2",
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
                && plan["results"][0]["error"] == json!({
                    "code":"invalid_input","fields":{"parent_id":["is outside your Company access"]}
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
                .contains("outside your Company access"),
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
        .ok_or_else(|| format!("browser create missing: {}", browser_result.notice))?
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
            "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed)
             SELECT $1,$2,capability,true FROM unnest($3::text[]) AS capability
             ON CONFLICT (tenant_id,user_id,capability) DO UPDATE SET is_allowed=true",
            &[
                &tenant,
                &manager.user(),
                &vec![
                    "admin.user.sso.manage",
                    "admin.authz.role.update",
                    "admin.authz.role.list",
                ],
            ],
        )
        .await?;
    client
        .execute(
            "UPDATE core_agent_connections SET permission_level='skip_review'
         WHERE id=$1 AND tenant_id=$2",
            &[&agent.claims.connection, &tenant],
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
    };
    let tool = |name: &str, arguments: Value| {
        json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments},
        })
    };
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
    let first = json!({"name":format!("First reviewed batch {stamp}"),"code":format!("first_review_batch_{stamp}")});
    let request = tool(
        "review_entries",
        json!({"key":CREATE,"entries":[first,draft]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(opened_review) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing opened review".into());
    };
    let review_id = opened_review["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("missing browser review ID")?;
    let unverified = tool(
        "review_entries",
        json!({"replaces":review_id,"company_browser_handoff":true,"key":CREATE,"entries":[draft],
            "completed_results":[{"record":{"id":999999}}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(unverified) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &unverified).await
    else {
        return Err("missing response for unsupported receipt field".into());
    };
    checks.check(
        "a Company handoff refuses caller-supplied saved receipts",
        unverified["result"]["isError"] == true
            && unverified["result"]["structuredContent"]["fields"]["completed_results"].is_array(),
        unverified,
    );
    let request = tool(
        "commit",
        json!({"review_id":review_id,"operations":[{"key":CREATE,"input":first}]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(first_saved) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing first batch response".into());
    };
    let first_receipt =
        &first_saved["result"]["structuredContent"]["results"][0]["result"]["result"];
    let first_id = first_receipt["record"]["id"]
        .as_i64()
        .ok_or("missing first saved company")?;
    let mut edited = draft;
    edited
        .as_object_mut()
        .ok_or("expected review draft object")?
        .remove("metadata");
    edited["create_anyway"] = json!({"reason":REASON,"candidate_ids":[agent_baseline]});
    let request = tool(
        "commit",
        json!({"review_id":review_id,
        "operations":[{"key":CREATE,"input":edited}]}),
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
            && external["result"]["structuredContent"]["error"] == "browser_review_required",
        external,
    );
    let replacement = tool(
        "review_entries",
        json!({"replaces":review_id,"company_browser_handoff":true,
            "key":CREATE,"entries":[edited]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(opened_replacement) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &replacement).await
    else {
        return Err("missing replacement review response".into());
    };
    let replacement_id = opened_replacement["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("replacement review did not open")?;
    let request = tool(
        "commit",
        json!({"review_id":replacement_id,
        "operations":[{"key":CREATE,"input":edited}]}),
    );
    let browser_pages = app.services.get::<Pages>("core/agent.pages")?;
    let mut browser_review = browser_pages
        .0
        .mount(PageRequest {
            db,
            operation: "review",
            scope: Some(&manager),
            path: &HashMap::from([("review".into(), replacement_id.to_owned())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("could not mount trusted browser review")?;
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
            && trace == Some(format!("review-{replacement_id}"))
            && values["create_anyway"] == json!({"reason":REASON,"candidate_ids":[agent_baseline]})
            && receipt["results"][0]["result"]["result"]["record"]["metadata"].is_null(),
        (permission, trace, values),
    );
    let finished = tool(
        "review_outcome",
        json!({"review_id":replacement_id,"status":"saved",
        "outcome":{"final_operations":[{"key":CREATE,"input":edited}],
            "results":[receipt["results"][0]["result"]["result"]]}}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(finished) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &finished).await
    else {
        return Err("missing completed review response".into());
    };
    let request = tool("review_status", json!({"review_id":review_id}));
    let bilibi_agent_api::mcp::Outcome::Reply(status) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing review status response".into());
    };
    let status = &status["result"]["structuredContent"];
    checks.check(
        "the replaced review points to the new review without publishing earlier receipts",
        first_id != saved_id
            && status["status"] == "replaced"
            && status["outcome"]["replaced_by"] == replacement_id
            && status["outcome"].get("results").is_none(),
        status,
    );
    let repeated = tool(
        "review_entries",
        json!({"replaces":replacement_id,"company_browser_handoff":true,"key":CREATE,"entries":[edited]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(repeated) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &repeated).await
    else {
        return Err("missing stale replacement response".into());
    };
    checks.check(
        "a stale card cannot open an actionable replacement after the browser saves",
        finished["result"]["structuredContent"]["status"] == "saved"
            && repeated["result"]["isError"] == true
            && repeated["result"]["structuredContent"]["review_id"].is_null(),
        (finished, repeated),
    );

    let sso = "core.user.sso.configure";
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES($1,$2,$3)",
            &[&tenant, &1_i64, &agent_baseline],
        )
        .await?;
    let sso_draft = json!({
        "company_id":agent_baseline,"configuration":"{}","client_secret":null,
    });
    let operations = json!([
        {"key":CREATE,"input":{"name":"Linked Company and SSO review","code":format!("linked_sso_{stamp}")}},
        {"key":sso,"input":sso_draft},
    ]);
    let request = tool("review_entries", json!({"operations":operations}));
    let bilibi_agent_api::mcp::Outcome::Reply(opened) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing linked review response".into());
    };
    let opened_id = opened["result"]["structuredContent"]["review_id"]
        .as_str()
        .ok_or("missing linked review ID")?;
    let ordinary = tool(
        "review_entries",
        json!({"replaces":opened_id,"operations":operations}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(ordinary) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &ordinary).await
    else {
        return Err("missing ordinary replacement response".into());
    };
    let ordinary = &ordinary["result"]["structuredContent"];
    let ordinary_id = ordinary["review_id"]
        .as_str()
        .ok_or("missing ordinary replacement ID")?;
    checks.check(
        "an ordinary replacement discards a null write-only value",
        ordinary
            .pointer("/operations/1/input/client_secret")
            .is_none(),
        ordinary,
    );
    let handoff = tool(
        "review_entries",
        json!({"replaces":ordinary_id,"company_browser_handoff":true,"operations":operations}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(handoff) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &handoff).await
    else {
        return Err("missing linked handoff response".into());
    };
    let handoff = &handoff["result"]["structuredContent"];
    let handoff_id = handoff["review_id"]
        .as_str()
        .ok_or("missing linked handoff ID")?;
    checks.check(
        "the Company handoff asks for the SSO secret again",
        handoff.pointer("/operations/1/input/client_secret") == Some(&Value::Null),
        handoff,
    );
    let mut handoff_page = browser_pages
        .0
        .mount(PageRequest {
            db,
            operation: "review",
            scope: Some(&manager),
            path: &HashMap::from([("review".into(), handoff_id.to_owned())]),
            query: &HashMap::new(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("could not mount linked handoff")?;
    let mut omitted = operations.clone();
    omitted[1]["input"]
        .as_object_mut()
        .ok_or("missing SSO draft")?
        .remove("client_secret");
    let request = tool(
        "commit",
        json!({"review_id":handoff_id,"operations":omitted}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(inline_refusal) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing inline omission refusal".into());
    };
    let browser_refusal = send(
        db,
        &mut handoff_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":request.to_string()}),
    )
    .await?;
    let browser_refusal = browser_refusal
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"])
        .ok_or("missing browser omission refusal")?;
    let no_write = client
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM companies WHERE tenant_id=$1 AND code=$2)
                AND NOT EXISTS (SELECT 1 FROM user_identity_providers WHERE tenant_id=$1 AND company_id=$3)",
            &[&tenant, &format!("linked_sso_{stamp}"), &agent_baseline],
        )
        .await?
        .get::<_, bool>(0);
    checks.check(
        "both commit paths refuse omission before writing the linked Company or SSO provider",
        [&inline_refusal, browser_refusal].iter().all(|reply| {
            reply["result"]["isError"] == true
                && reply["result"]["structuredContent"]["fields"]["operations"]
                    == json!(["Keep all steps and re-enter the write-only fields in Bilibi before approving."])
        }) && no_write,
        (inline_refusal, browser_refusal, no_write),
    );

    let enrollment = app
        .user
        .begin_two_factor(db, &manager, bilibi_walkthrough_fixture::PASSWORD)
        .await
        .map_err(|error| format!("begin 2FA: {error:?}"))?;
    app.user
        .confirm_two_factor(db, &manager, &authenticator_code(&enrollment.key, -1))
        .await
        .map_err(|error| format!("confirm 2FA: {error:?}"))?;

    let secret = format!("walkthrough-reentry-{stamp}");
    let mut completed = operations;
    completed[1]["input"]["client_secret"] = json!(secret);
    let request = tool(
        "commit",
        json!({
            "review_id":handoff_id,"operations":completed,
            "step_up_code":format!("core.user.authenticator:{}", authenticator_code(&enrollment.key, 0)),
        }),
    );
    let saved = send(
        db,
        &mut handoff_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":request.to_string()}),
    )
    .await?;
    let saved = saved
        .events
        .iter()
        .find(|(name, _)| *name == "app-frame")
        .map(|(_, event)| &event["message"]["result"]["structuredContent"])
        .ok_or("missing linked receipt")?;
    let company_id = saved["results"][0]["result"]["result"]["record"]["id"]
        .as_i64()
        .ok_or_else(|| format!("missing linked company: {saved}"))?;
    let provider = client
        .query_one(
            "SELECT p.id,p.sealed_runtime FROM user_identity_providers p
             JOIN companies c ON c.tenant_id=p.tenant_id
             WHERE p.tenant_id=$1 AND p.company_id=$2 AND c.id=$3 AND c.code=$4",
            &[
                &tenant,
                &agent_baseline,
                &company_id,
                &format!("linked_sso_{stamp}"),
            ],
        )
        .await?;
    let provider_id: i64 = provider.get(0);
    let runtime = settings.open_owned(
        "core/user.sso.connection",
        tenant,
        provider_id,
        &provider.get::<_, Value>(1),
    )?;
    checks.check(
        "the trusted bridge saves both records and the provider receives the re-entered value",
        runtime["client_secret"].as_str() == Some(secret.as_str()),
        provider_id,
    );
    let request = tool(
        "review_outcome",
        json!({"review_id":handoff_id,"status":"saved",
            "outcome":{"final_operations":completed,"results":saved["results"]}}),
    );
    let reported = send(
        db,
        &mut handoff_page,
        &manager,
        &login.token,
        &json!({"type":"app-frame","bridge":request.to_string()}),
    )
    .await?;
    let request = tool("review_status", json!({"review_id":handoff_id}));
    let bilibi_agent_api::mcp::Outcome::Reply(status) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &request).await
    else {
        return Err("missing status after secret re-entry".into());
    };
    let status = &status["result"]["structuredContent"];
    let outcome = &status["outcome"];
    checks.check(
        "an unchanged handoff reports saved and omits the re-entered secret",
        reported.events.iter().any(|(name, event)| {
            *name == "app-frame"
                && event["message"]["result"]["structuredContent"]["status"] == "saved"
        }) && status["status"] == "saved"
            && outcome.pointer("/final_operations/1/input").is_some()
            && outcome
                .pointer("/final_operations/1/input/client_secret")
                .is_none()
            && !outcome.to_string().contains(&secret),
        handoff_id,
    );
    let correction = tool(
        "review_entries",
        json!({"replaces":handoff_id,"key":sso,"entries":[sso_draft]}),
    );
    let bilibi_agent_api::mcp::Outcome::Reply(correction) =
        bilibi_agent_api::mcp::dispatch(db, &registry, &plans, Some(session()), &correction).await
    else {
        return Err("missing ordinary correction response".into());
    };
    let correction = &correction["result"]["structuredContent"];
    checks.check(
        "an ordinary correction can open after its predecessor ends",
        correction["review_id"].is_string()
            && correction.pointer("/entries/0/client_secret").is_none(),
        correction,
    );

    if checks.0 > 0 {
        return Err(format!("{} checks failed", checks.0).into());
    }
    println!("PASS all Company create parity checks");
    Ok(())
}
