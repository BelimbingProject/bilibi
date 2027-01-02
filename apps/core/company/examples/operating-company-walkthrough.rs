//! A desk (or explicit All desks grant) is the access gate for company-scoped
//! work (ADR 19).
//!
//! A staff account reaches only the operating companies where it holds a desk
//! (or All desks) and the required role capability. A trading partner, another
//! tenant's company, a soft-deleted company and company 0 are always refused.
//! A browser session, and an AI connection through the sign-in it was approved
//! with, still has to satisfy a company that enforces SSO.
use bilibi_activity::{Activities, Common, Draft, EventInput};
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Channels, Definitions, DoorError, Handler, Operation, OperationClient, OperationFuture,
    Registry, WriteHandler, DEFINITIONS,
};
use bilibi_core::agent::{
    code_challenge, AgentAccess, AgentClaims, AuthorizeParams, ClientRegistration, CodeExchange,
    Decision, OAuthError, CLIENT_ID,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_postgres::Transaction;

static ACTIVITIES: OnceLock<Arc<Activities>> = OnceLock::new();

/// A write that names its company and files an activity along with itself, as a
/// Domain write does.
struct CompanyNote;

impl CompanyNote {
    fn activities() -> bilibi_agent_api::Result<&'static Activities> {
        ACTIVITIES
            .get()
            .map(Arc::as_ref)
            .ok_or(Error::Internal.into())
    }
    fn draft(input: &Value) -> Draft {
        Draft::event(&EventInput {
            common: Common {
                title: bilibi_agent_api::text_field(input, "title"),
                ..Common::default()
            },
            ..EventInput::default()
        })
    }
}

impl WriteHandler for CompanyNote {
    fn owner(&self) -> &'static str {
        "core/company"
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            Self::activities()?
                .preview_create(client, scope, &Self::draft(input))
                .await
                .map_err(|error| bilibi_agent_api::invalid("title", error.to_string()))?;
            Ok(json!({"after": input}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let filed = Self::activities()?
                .create(tx, scope, &Self::draft(input))
                .await
                .map_err(|error| bilibi_agent_api::invalid("title", error.to_string()))?;
            Ok(json!({"company_id": filed.company_id}).into())
        })
    }
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core.company.walkthrough-note",
        Provenance {
            module: "core/company",
            source: file!(),
            line: line!(),
        },
        &Definitions {
            operations: &[Operation {
                key: "core.company.walkthrough_note.file",
                title: "Note an activity for a company",
                summary: "Walkthrough-only write that files an activity along with itself",
                keywords: &["walkthrough"],
                capability: "core.activity.manage",
                input: || json!({"type":"object","required":["company_id","title"],"properties":{
                    "company_id":{"type":"integer","minimum":1},
                    "title":{"type":"string"}
                }}),
                output: || json!({"type":"object"}),
                handler: Handler::SafeWrite(&CompanyNote),
                channels: Channels::Every,
                step_up: &[],
            }],
            guides: &[],
        },
    )
}

struct AgentPlan<'a> {
    grants: &'a AgentAccess,
    claims: &'a AgentClaims,
}
impl PlanAuthority for AgentPlan<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .grants
                .prove(tx, self.claims, true, "operating-company-walkthrough", None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

async fn connect_full_access(
    db: &mut bilibi_database::Db,
    grants: &AgentAccess,
    browser_scope: &Scope,
    label: &str,
) -> Result<(AgentClaims, Scope)> {
    let (claims, _) = connect_device(db, grants, browser_scope, label).await?;
    let scope = grants
        .seal(db, &claims, "operating-company-walkthrough", None)
        .await
        .map_err(|error| format!("seal failed: {error:?}"))?;
    Ok((claims, scope))
}

async fn connect_device(
    db: &mut bilibi_database::Db,
    grants: &AgentAccess,
    browser_scope: &Scope,
    label: &str,
) -> Result<(AgentClaims, String)> {
    let device = grants
        .start_device(db, CLIENT_ID, label)
        .await
        .map_err(|error| format!("start_device failed: {error:?}"))?;
    grants
        .decide(db, browser_scope, &device.user_code, Decision::Approve)
        .await
        .map_err(|error| format!("decide failed: {error:?}"))?;
    tokio::time::sleep(std::time::Duration::from_secs(device.interval.try_into()?)).await;
    let tokens = grants
        .exchange(db, CLIENT_ID, &device.device_code)
        .await
        .map_err(|error| format!("exchange failed: {error:?}"))?;
    let claims = grants
        .authenticate(db, &tokens.access_token, None)
        .await
        .map_err(|error| format!("authenticate failed: {error:?}"))?;
    Ok((claims, tokens.access_token))
}

/// Connects an app the way most AI apps do: the person approves it in the
/// browser and the app redeems the returned code.
async fn connect_by_code(
    db: &mut bilibi_database::Db,
    grants: &AgentAccess,
    browser_scope: &Scope,
) -> Result<AgentClaims> {
    let (callback, resource) = (
        "https://app.example.test/callback",
        "https://bilibi.localhost/mcp",
    );
    let verifier = "walkthrough-company-sign-in-verifier-with-enough-entropy";
    let failed = |error: OAuthError| format!("connect by code failed: {error:?}");
    let client = grants
        .register_client(
            db,
            &serde_json::from_value::<ClientRegistration>(
                json!({"client_name":"Company sign-in app","redirect_uris":[callback]}),
            )?,
        )
        .await
        .map_err(failed)?;
    let client_id = client["client_id"]
        .as_str()
        .ok_or("no client_id")?
        .to_owned();
    let params = AuthorizeParams {
        client_id: client_id.clone(),
        redirect_uri: callback.into(),
        response_type: "code".into(),
        resource: resource.into(),
        scope: None,
        code_challenge: code_challenge(verifier),
        code_challenge_method: "S256".into(),
        state: None,
    };
    let code = grants
        .authorize(db, browser_scope, &params, resource)
        .await
        .map_err(failed)?;
    let tokens = grants
        .exchange_code(
            db,
            &CodeExchange {
                code,
                client_id,
                redirect_uri: callback.into(),
                code_verifier: verifier.into(),
                resource: resource.into(),
            },
            resource,
        )
        .await
        .map_err(failed)?;
    Ok(grants
        .authenticate(db, &tokens.access_token, Some(resource))
        .await
        .map_err(failed)?)
}

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn exchange(address: &str, token: &str, path: &str) -> Result<(u16, String)> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nCookie: {}={token}\r\nAccept: text/html\r\nConnection: close\r\n\r\n",
        bilibi_web::STAFF_COOKIE
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("no response head")?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or("no response status")?;
    Ok((status, body.to_owned()))
}

/// A read as an AI app sends it, through the `/api/v1` door.
async fn call_read(address: &str, token: &str, key: &str) -> Result<serde_json::Value> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let body = json!({"input": {}}).to_string();
    let request = format!(
        "POST /api/v1/operations/{key}/call HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("no response head")?;
    require(
        head.contains(" 200 "),
        format!("{key} did not answer: {text}"),
    )?;
    let start = body.find('{').ok_or("no JSON body")?;
    let end = body.rfind('}').ok_or("no JSON body")?;
    Ok(serde_json::from_str(&body[start..=end])?)
}

async fn count(db: &mut bilibi_database::Db, sql: &str) -> Result<i64> {
    let count = db.get().await?.query_one(sql, &[]).await?.get(0);
    db.release();
    Ok(count)
}

fn require(ok: bool, detail: impl Into<String>) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(detail.into().into())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_OPERATING_COMPANY").as_deref() != Ok("disposable") {
        return Err("set BILIBI_OPERATING_COMPANY=disposable for this walkthrough".into());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &format!("http://{address}"))?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let key = "admin.import.view";
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 91, kind, 'one-company@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(91,1,91,'One company')",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 92, kind, 'tenant-wide@example.test', password_hash, last_tenant_id FROM user_identities WHERE id = 4",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(92,1,92,'Tenant wide')",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_picklist_values(tenant_id,list,code,label,position,is_default) VALUES(1,'core.team.kind','team','Team',1,true),(1,'core.activity.tags','note','Note',1,false) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        let role: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description) VALUES(1,'One company','one-company',false,false,'') RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(1,$1,$2)",
                &[&role, &key],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(1,91,$1,2)",
                &[&role],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1, 92, id FROM roles WHERE tenant_id = 1 AND grant_all AND name = 'admin'",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO companies(id,tenant_id,name,code,status) VALUES(9001,1,'Walkthrough partner','wt_partner','active'),(9002,1,'Walkthrough deleted','wt_deleted','active')",
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE companies SET deleted_at = now() WHERE tenant_id = 1 AND id = 9002",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) SELECT 1, 1, 9001, id FROM company_relationship_roles WHERE tenant_id = 1 AND code = 'customer'",
                &[],
            )
            .await?;
    }
    let password = bilibi_walkthrough_fixture::PASSWORD;
    let one = app
        .user
        .login(db, "one-company@example.test", password)
        .await?
        .token;
    let wide = app
        .user
        .login(db, "tenant-wide@example.test", password)
        .await?
        .token;
    let client = db.get().await?;
    let one_scope = app.security.sessions.check(&**client, &one).await?;
    let wide_scope = app.security.sessions.check(&**client, &wide).await?;
    require(
        one_scope.current_company().is_none() && wide_scope.current_company().is_none(),
        "neither account has a desk yet",
    )?;
    client
        .batch_execute(
            "INSERT INTO company_departments(id,tenant_id,company_id,department_type_id,status)
             VALUES (201,1,2,1,'inactive'), (202,1,2,2,'suspended'),
                    (203,1,2,4,'active'), (204,1,2,3,'active')",
        )
        .await?;
    require(
        matches!(
            bilibi_company::department_choices(&**client, &one_scope, 2, "").await,
            Err(Error::Forbidden)
        ),
        "a role alone must not expose the departments of a workplace",
    )?;
    // Desk is the access gate: without a desk (and with all_desks = false),
    // neither an ADR 20 company-bound role nor a tenant-wide role reaches any
    // operating company.
    require(
        bilibi_company::work_companies(&**client, &one_scope, &[key])
            .await?
            .is_empty()
            && matches!(
                bilibi_company::authorize_work_target(&**client, &one_scope, 2, key).await,
                Err(Error::Forbidden)
            ),
        "a company-bound role without a desk is refused",
    )?;
    require(
        bilibi_company::work_companies(&**client, &wide_scope, &[key])
            .await?
            .is_empty()
            && matches!(
                bilibi_company::authorize_work_target(&**client, &wide_scope, 1, key).await,
                Err(Error::Forbidden)
            )
            && matches!(
                bilibi_company::authorize_work_target(&**client, &wide_scope, 2, key).await,
                Err(Error::Forbidden)
            ),
        "a tenant-wide role without a desk or all_desks is refused",
    )?;
    // Give `one` (user 91) an explicit desk at company 2, and `wide` (user 92)
    // an explicit desk ONLY at company 1. Company 2 sits outside the primary
    // hierarchy. Trading with it must neither remove nor grant a desk.
    client
        .batch_execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,91,2),(1,92,1);
             INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id)
             SELECT 1, 1, 2, id FROM company_relationship_roles WHERE tenant_id=1 AND code='vendor';",
        )
        .await?;
    let one_scope = app.security.sessions.check(&**client, &one).await?;
    let wide_scope = app.security.sessions.check(&**client, &wide).await?;
    let one_companies = bilibi_company::work_companies(&**client, &one_scope, &[key]).await?;
    require(
        bilibi_company::department_choices(&**client, &one_scope, 2, "").await?
            == [(204, "Finance".into()), (203, "Sales".into())]
            && bilibi_company::department_choices(&**client, &one_scope, 2, " FIN ").await?
                == [(204, "Finance".into())],
        "a staff picker offers only active departments at the desk, by name",
    )?;
    for outside in [1, 100] {
        require(
            matches!(
                bilibi_company::department_choices(&**client, &one_scope, outside, "").await,
                Err(Error::Forbidden)
            ),
            "department names must not cross a desk or tenant boundary",
        )?;
    }
    let without_session = app
        .services
        .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?
        .authenticate(
            &**client,
            one_scope.tenant(),
            one_scope.user(),
            String::new(),
        )
        .await?;
    require(
        matches!(
            bilibi_company::department_choices(&**client, &without_session, 2, "").await,
            Err(Error::Forbidden)
        ),
        "a desk without a signed-in session must not expose department names",
    )?;
    require(
        one_scope.current_company().map(|id| id.get()) == Some(2)
            && one_companies.len() == 1
            && one_companies[0].id.get() == 2,
        format!("a vendor link must preserve the staff desk at company 2, got {one_companies:?}"),
    )?;
    require(
        bilibi_company::authorize_work_target(&**client, &one_scope, 2, key)
            .await
            .is_ok(),
        "the one-company role works in its company once seated there",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &one_scope, 1, key).await,
            Err(Error::Forbidden)
        ),
        "the one-company role does not reach another operating company",
    )?;
    let choices = bilibi_company::writable_operating_companies(&**client, &wide_scope).await?;
    require(
        choices.iter().any(|company| company.id == 2)
            && !choices.iter().any(|company| company.id == 9001),
        "a staffed vendor remains a desk choice and an outside customer does not",
    )?;
    let wide_single_desk = bilibi_company::work_companies(&**client, &wide_scope, &[key]).await?;
    require(
        wide_single_desk.len() == 1
            && wide_single_desk[0].id.get() == 1
            && bilibi_company::authorize_work_target(&**client, &wide_scope, 1, key)
                .await
                .is_ok()
            && matches!(
                bilibi_company::authorize_work_target(&**client, &wide_scope, 2, key).await,
                Err(Error::Forbidden)
            ),
        "a tenant-wide role with a desk only at company 1 reaches company 1 and is refused at company 2",
    )?;
    // Grant explicit all_desks to `wide` (user 92): opens all operating
    // companies (never trading partners).
    db.release();
    app.user.set_all_desks(db, &wide_scope, 92, true).await?;
    app.user.set_all_desks(db, &wide_scope, 92, false).await?;
    let client = db.get().await?;
    let wide_scope = app.security.sessions.check(&**client, &wide).await?;
    require(
        bilibi_company::work_companies(&**client, &wide_scope, &[key])
            .await?
            .iter()
            .map(|company| company.id.get())
            .eq([1]),
        "turning off one's own All desks grant returns the account to its explicit desk",
    )?;
    db.release();
    app.user.set_all_desks(db, &wide_scope, 92, true).await?;
    let client = db.get().await?;
    let wide_scope = app.security.sessions.check(&**client, &wide).await?;
    let wide_companies = bilibi_company::work_companies(&**client, &wide_scope, &[key]).await?;
    require(
        wide_companies.iter().any(|company| company.id.get() == 1)
            && wide_companies.iter().any(|company| company.id.get() == 2)
            && wide_companies
                .iter()
                .all(|company| company.id.get() != 9001),
        "a tenant-wide role with explicit all_desks reaches operating companies and not the trading partner",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 9001, key).await,
            Err(Error::Forbidden)
        ),
        "a trading partner is refused",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 100, key).await,
            Err(Error::NotFound)
        ),
        "another tenant's company is not found",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 9002, key).await,
            Err(Error::NotFound)
        ),
        "a soft-deleted company is not found",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 0, key).await,
            Err(Error::Invalid)
        ),
        "company 0 is invalid",
    )?;
    // The batch work-target check and the batch effective-grant read give each
    // account the same answer as the single-account calls, including a
    // suspended account, an explicit denial and an account with no desk.
    client
        .batch_execute(
            "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
             SELECT 94, kind, 'batch-suspended@example.test', password_hash, last_tenant_id FROM user_identities WHERE id=4;
             INSERT INTO users(id,tenant_id,identity_id,name,status) VALUES(94,1,94,'Batch suspended','suspended');
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,94,1);
             INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,94,'admin.import.view',true);
             INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE
             SELECT 95, kind, 'batch-denied@example.test', password_hash, last_tenant_id FROM user_identities WHERE id=4;
             INSERT INTO users(id,tenant_id,identity_id,name) VALUES(95,1,95,'Batch denied');
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,95,1);
             INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,95,'admin.import.view',false);",
        )
        .await?;
    let authentication = app
        .services
        .get::<bilibi_tenancy::Authentication>("base/tenancy.authentication")?;
    let batch_accounts = [91_i64, 92, 1, 2, 4, 94, 95, 999999];
    for company in [None, Some(1), Some(2)] {
        let single = {
            let mut answers = Vec::new();
            for &account in &batch_accounts {
                answers.push(
                    bilibi_authz::effective_capabilities_in_company(
                        &**client,
                        &wide_scope,
                        account,
                        company,
                    )
                    .await?,
                );
            }
            answers
        };
        let batch = bilibi_authz::effective_capabilities_in_company_many(
            &**client,
            &wide_scope,
            &batch_accounts,
            company,
        )
        .await?;
        require(
            batch.len() == single.len()
                && batch
                    .iter()
                    .zip(&single)
                    .all(|(one, each)| format!("{one:?}") == format!("{each:?}")),
            format!("effective capabilities batch parity for company {company:?}"),
        )?;
    }
    let mut probe_scopes = Vec::new();
    for &account in &batch_accounts {
        if let Ok(one) = authentication
            .authenticate(&**client, 1, account, String::new())
            .await
        {
            probe_scopes.push(one);
        }
    }
    for company in [1_i64, 2] {
        for capability in [key, bilibi_company::UPDATE] {
            let batch = bilibi_authz::authorize_company_proofs(
                &**client,
                &probe_scopes,
                company,
                capability,
            )
            .await?;
            let mut single = Vec::new();
            for one in &probe_scopes {
                single.push(
                    bilibi_authz::authorize_company_proof(&**client, one, company, capability)
                        .await,
                );
            }
            require(
                batch.len() == single.len()
                    && batch
                        .iter()
                        .zip(&single)
                        .all(|(one, each)| format!("{one:?}") == format!("{each:?}")),
                format!("company proof batch parity for {capability} in {company}"),
            )?;
        }
    }
    for company in [1_i64, 2, 9001, 9002, 100] {
        for capability in [key, bilibi_company::UPDATE] {
            let batch = bilibi_company::authorize_work_targets(
                &**client,
                &authentication,
                &wide_scope,
                company,
                capability,
                &batch_accounts,
            )
            .await?;
            let mut single = Vec::new();
            for &account in &batch_accounts {
                let answer = match authentication
                    .authenticate(&**client, 1, account, String::new())
                    .await
                {
                    Ok(one) => {
                        bilibi_company::authorize_work_target(&**client, &one, company, capability)
                            .await
                            .map(|_| ())
                    }
                    Err(error) => Err(error),
                };
                single.push(answer);
            }
            require(
                batch.len() == single.len()
                    && batch
                        .iter()
                        .zip(&single)
                        .all(|(one, each)| format!("{one:?}") == format!("{each:?}")),
                format!("work target batch parity for {capability} in {company}"),
            )?;
        }
    }
    client
        .batch_execute(
            "DELETE FROM principal_capabilities WHERE tenant_id=1 AND user_id IN (94,95);
             DELETE FROM user_desks WHERE tenant_id=1 AND user_id IN (94,95);
             DELETE FROM users WHERE tenant_id=1 AND id IN (94,95);
             DELETE FROM user_identities WHERE id IN (94,95);",
        )
        .await?;
    let provider: i64 = client
        .query_one(
            "INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method,enabled,enforce_sso) VALUES(1,2,'wt-sso',92,'oidc',true,true) RETURNING id",
            &[],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) VALUES(1,$1,2,92,'https://example.test','wide')",
            &[&provider],
        )
        .await?;
    let company = bilibi_party_ids::OrganisationId::new(2)?;
    require(
        matches!(
            bilibi_company::department_choices(&**client, &wide_scope, 2, "").await,
            Err(Error::Forbidden)
        ),
        "department choices must respect the workplace sign-in policy even with All desks",
    )?;
    require(
        matches!(
            bilibi_company::authorize_work_target(&**client, &wide_scope, 2, key).await,
            Err(Error::Forbidden)
        ),
        "a password session is refused when the company requires its own sign-in",
    )?;
    require(
        bilibi_company::work_companies(&**client, &wide_scope, &[key])
            .await?
            .iter()
            .all(|company| company.id.get() != 2),
        "batched work reach respects the same sign-in policy",
    )?;
    let grants = app.services.get::<AgentAccess>("core/agent.grants")?;
    let (password_claims, password_ai) =
        connect_full_access(db, &grants, &wide_scope, "Password approval").await?;
    let sso_token = "walkthrough-company-sign-in";
    let sso_session = bilibi_base::session::session_id(sso_token);
    let client = db.get().await?;
    client
        .execute(
            "INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority,authentication_tenant_id,authentication_provider_id,authentication_company_id) VALUES($1,1,92,'sso-csrf',now()+interval '1 hour','tenant_sso',1,$2,2)",
            &[&sso_session, &provider],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_external_sessions(tenant_id,provider_id,user_id,subject,session_hash) VALUES(1,$1,92,'wide',decode($2,'hex'))",
            &[&provider, &sso_session],
        )
        .await?;
    let sso_scope = app.security.sessions.check(&**client, sso_token).await?;
    let refused = bilibi_company::authorize_work_target(&**client, &password_ai, 2, key).await;
    require(
        matches!(refused, Err(Error::Forbidden))
            && !bilibi_tenancy::satisfies_sign_in(&**client, &password_ai, company).await?
            && bilibi_company::authorize_work_target(&**client, &password_ai, 1, key)
                .await
                .is_ok(),
        "an AI connection approved with a password follows the same company rule",
    )?;
    let switch = app
        .services
        .get::<Plans>("base/agent_api.plans")?
        .preview(
            db,
            &AgentPlan {
                grants: &grants,
                claims: &password_claims,
            },
            &[PlannedOperation {
                key: "core.agent.company.switch".into(),
                input: json!({"company_id": 2}),
            }],
        )
        .await?;
    require(
        switch["valid"] == false && switch.to_string().contains("connect this app again"),
        format!("switching to that company says how to get there: {switch}"),
    )?;
    let client = db.get().await?;
    require(
        bilibi_company::authorize_work_target(&**client, &sso_scope, 2, key)
            .await
            .is_ok(),
        "a company sign-in session works in that company",
    )?;
    let (sso_claims, _) =
        connect_full_access(db, &grants, &sso_scope, "Company sign-in approval").await?;
    let code_claims = connect_by_code(db, &grants, &sso_scope).await?;
    // The connection outlives the browser session that approved it (ADR 43).
    let client = db.get().await?;
    client
        .batch_execute("DELETE FROM user_external_sessions WHERE user_id=92")
        .await?;
    client
        .execute("DELETE FROM sessions WHERE id=$1", &[&sso_session])
        .await?;
    let sso_ai = grants
        .seal(db, &sso_claims, "operating-company-walkthrough", None)
        .await
        .map_err(|error| format!("seal failed: {error:?}"))?;
    let code_ai = grants
        .seal(db, &code_claims, "operating-company-walkthrough", None)
        .await
        .map_err(|error| format!("seal failed: {error:?}"))?;
    let client = db.get().await?;
    for ai in [&sso_ai, &code_ai] {
        require(
            bilibi_company::authorize_work_target(&**client, ai, 2, key)
                .await
                .is_ok(),
            "an AI connection approved through the company sign-in keeps working there",
        )?;
    }
    client
        .batch_execute("DELETE FROM user_external_identities WHERE user_id=92; INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) SELECT 1,id,2,92,'https://example.test','another' FROM user_identity_providers WHERE public_id='wt-sso'")
        .await?;
    for ai in [&sso_ai, &code_ai] {
        require(
            matches!(
                bilibi_company::authorize_work_target(&**client, ai, 2, key).await,
                Err(Error::Forbidden)
            ),
            "the connection stops there when the account link it was approved under is removed",
        )?;
    }
    // Tenant 2 has one primary operating company (100); add a customer trading
    // partner (9003) and a deskless tenant-wide admin (93) to prove that
    // trading partners do not break sole-operating-company resolution,
    // core.company.reachable, or plan work_company_id.
    client
        .execute(
            "INSERT INTO companies(id,tenant_id,name,code,status) VALUES(9003,2,'Tenant 2 partner','t2_partner','active')",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO company_relationship_roles(tenant_id,code,name,inverse_name) VALUES(2,'customer','Customer','Supplier') ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO company_relationships(tenant_id,source_organisation_id,target_organisation_id,role_id) \
             SELECT 2, 100, 9003, id FROM company_relationship_roles WHERE tenant_id = 2 AND code = 'customer'",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE \
             SELECT 93, kind, 'tenant2-wide@example.test', password_hash, 2 FROM user_identities WHERE id = 4",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO users(id,tenant_id,identity_id,name) VALUES(93,2,93,'Tenant 2 wide')",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,93,100)",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description) VALUES(2,'Tenant 2 Admin','t2_admin',false,true,'')",
            &[],
        )
        .await?;
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) \
             SELECT 2, 93, id FROM roles WHERE tenant_id = 2 AND code = 't2_admin'",
            &[],
        )
        .await?;
    require(
        bilibi_company::sole_writable_operating_company(&**client, 1)
            .await?
            .is_none(),
        "tenant 1 has two operating companies so sole_writable_operating_company must be None",
    )?;
    require(
        bilibi_company::sole_writable_operating_company(&**client, 2).await? == Some(100),
        "tenant 2 has one operating company plus a customer so sole_writable_operating_company must be 100",
    )?;
    db.release();

    // An explicit desk outside the primary hierarchy also counts before sign-in.
    // Roll back the fixture changes before using this account for the AI checks.
    let tx = db.get_mut().await?.transaction().await?;
    tx.execute(
        "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,93,9003)",
        &[],
    )
    .await?;
    require(
        bilibi_company::is_operating_in(&*tx, 2, 9003).await?
            && bilibi_company::sole_writable_operating_company(&*tx, 2)
                .await?
                .is_none(),
        "a staffed customer counts as a second workplace for invitations",
    )?;
    tx.execute(
        "UPDATE users SET deleted_at=now(),status='deleted' WHERE tenant_id=2 AND id=93",
        &[],
    )
    .await?;
    require(
        !bilibi_company::is_operating_in(&*tx, 2, 9003).await?
            && !bilibi_company::is_operating_in(&*tx, 1, 9003).await?
            && bilibi_company::sole_writable_operating_company(&*tx, 2).await? == Some(100),
        "a deleted account's desks and another tenant's companies cannot open a workplace",
    )?;
    tx.rollback().await?;

    // Full access AI connections without desks (ADR 19 + ADR 43):
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;

    let (t1_claims, t1_agent) =
        connect_full_access(db, &grants, &wide_scope, "All-desks Tenant 1").await?;
    require(
        t1_agent.current_company().map(|id| id.get()) == Some(1),
        "all-desks tenant-1 agent starts at its default desk (company 1)",
    )?;
    let t1_hello = plans
        .hello(db, &t1_agent, None)
        .await?
        .ok_or("tenant-1 hello returned None")?;
    require(
        t1_hello["work_company_id"] == 1,
        format!("all-desks tenant-1 hello expected work_company_id 1, got {t1_hello}"),
    )?;
    let (_one_claims, one_agent) =
        connect_full_access(db, &grants, &one_scope, "Seated Company 2").await?;
    let choices = "core.company.department.choices";
    require(
        matches!(
            registry
                .read(
                    db,
                    &one_agent,
                    "core.company.department.list",
                    &json!({"company_id":2})
                )
                .await,
            Err(bilibi_agent_api::Error::Forbidden)
        ) && registry.read(db, &one_agent, choices, &json!({})).await?["result"]
            == json!([{"id":204,"name":"Finance"},{"id":203,"name":"Sales"}]),
        "without company view the agent gets only department IDs and names at the current desk",
    )?;
    require(
        matches!(
            registry
                .read(db, &one_agent, choices, &json!({"company_id":1}))
                .await,
            Err(bilibi_agent_api::Error::Backend(Error::Forbidden))
        ),
        "an agent must not read departments in another workplace",
    )?;
    let one_hello = plans
        .hello(db, &one_agent, None)
        .await?
        .ok_or("one-company hello returned None")?;
    require(
        one_hello["work_company_id"] == 2
            && one_agent.current_company().map(|id| id.get()) == Some(2),
        format!("single-reached-company hello expected work_company_id 2, got {one_hello}"),
    )?;
    let t1_reachable = registry
        .read(db, &t1_agent, "core.company.reachable", &json!({}))
        .await?;
    let t1_ids: Vec<i64> = t1_reachable["result"]
        .as_array()
        .ok_or("core.company.reachable did not return an array")?
        .iter()
        .filter_map(|entry| entry["id"].as_i64())
        .collect();
    require(
        t1_ids.contains(&1)
            && !t1_ids.contains(&2)
            && t1_ids.contains(&3)
            && !t1_ids.contains(&9001)
            && !t1_ids.contains(&9002)
            && !t1_ids.contains(&100),
        format!("tenant-1 core.company.reachable returned unexpected companies: {t1_ids:?}"),
    )?;
    let t1_authority = AgentPlan {
        grants: &grants,
        claims: &t1_claims,
    };
    let named_plan = plans
        .preview(
            db,
            &t1_authority,
            &[PlannedOperation {
                key: "core.team.create".into(),
                input: json!({"name": "Operating Team", "kind": "team", "company_id": 1, "leads": [92]}),
            }],
        )
        .await?;
    require(
        named_plan["valid"] == true && named_plan["work_company_id"] == 1,
        format!(
            "named operating company plan expected valid with work_company_id 1, got {named_plan}"
        ),
    )?;
    // A multi-step team plan (create in company 1 + add member) must pass
    // without a workplace conflict for a deskless connection and for a
    // seated connection working at another desk.
    let existing_team_id: i64 = {
        let client = db.get().await?;
        let id: i64 = client
            .query_one(
                "INSERT INTO core_teams(tenant_id,name,kind) VALUES(1,'Existing Team','team') RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO core_team_members(tenant_id,team_id,user_id,lead) VALUES(1,$1,92,true)",
                &[&id],
            )
            .await?;
        id
    };
    db.release();
    let create_then_add = plans
        .preview(
            db,
            &t1_authority,
            &[
                PlannedOperation {
                    key: "core.team.create".into(),
                    input: json!({"name": "Operating Team Two", "kind": "team", "company_id": 1, "leads": [92]}),
                },
                PlannedOperation {
                    key: "core.team.add_members".into(),
                    input: json!({"team_id": existing_team_id, "user_ids": [91]}),
                },
            ],
        )
        .await?;
    require(
        create_then_add["valid"] == true && create_then_add["work_company_id"] == 1,
        format!("deskless create-then-add team plan expected valid with work_company_id 1, got {create_then_add}"),
    )?;
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO principal_capabilities(tenant_id,user_id,capability,is_allowed) VALUES(1,1,'teams.manage',true) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,1,2) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
    }
    db.release();
    let seated_token = app
        .user
        .login(db, "manager@example.test", password)
        .await?
        .token;
    let seated_browser = {
        let client = db.get().await?;
        app.security
            .sessions
            .check(&**client, &seated_token)
            .await?
    };
    db.release();
    let (seated_claims, seated_agent) =
        connect_full_access(db, &grants, &seated_browser, "Seated Company 1").await?;
    let seated_authority = AgentPlan {
        grants: &grants,
        claims: &seated_claims,
    };
    let seated_create_then_add = plans
        .preview(
            db,
            &seated_authority,
            &[
                PlannedOperation {
                    key: "core.team.create".into(),
                    input: json!({"name": "Cross-desk Team", "kind": "team", "company_id": 2, "leads": [92]}),
                },
                PlannedOperation {
                    key: "core.team.add_members".into(),
                    input: json!({"team_id": existing_team_id, "user_ids": [91]}),
                },
            ],
        )
        .await?;
    require(
        seated_agent.current_company().map(|id| id.get()) == Some(1)
            && seated_create_then_add["valid"] == true
            && seated_create_then_add["work_company_id"] == 2,
        format!("seated create-then-add team plan across desks expected valid with work_company_id 2, got {seated_create_then_add}"),
    )?;
    // `core.company.update` uses the selected desk (`uses_selected_work_company`):
    // its `company_id` names the target record, not a workplace.
    let company1_version: i64 = {
        let client = db.get().await?;
        client
            .query_one(
                "SELECT version FROM companies WHERE tenant_id = 1 AND id = 1",
                &[],
            )
            .await?
            .get(0)
    };
    db.release();
    let target_record_plan = plans
        .preview(
            db,
            &t1_authority,
            &[PlannedOperation {
                key: "core.company.update".into(),
                input: json!({
                    "company_id": 1,
                    "version": company1_version,
                    "fields": {"website": "https://example.test"}
                }),
            }],
        )
        .await?;
    require(
        target_record_plan["valid"] == true && target_record_plan["work_company_id"] == 1,
        format!("uses_selected_work_company keeps selected desk work_company_id 1, got {target_record_plan}"),
    )?;
    let multi_company_plan = plans
        .preview(
            db,
            &seated_authority,
            &[
                PlannedOperation {
                    key: "core.team.create".into(),
                    input: json!({"name": "Team One", "kind": "team", "company_id": 1, "leads": [92]}),
                },
                PlannedOperation {
                    key: "core.team.create".into(),
                    input: json!({"name": "Team Two", "kind": "team", "company_id": 2, "leads": [92]}),
                },
            ],
        )
        .await;
    require(
        multi_company_plan
            .as_ref()
            .is_err_and(|error| format!("{error:?}").contains("one workplace per plan")),
        format!("multi-company plan across two reachable desks must be refused, got {multi_company_plan:?}"),
    )?;
    let partner_plan = plans
        .preview(
            db,
            &t1_authority,
            &[PlannedOperation {
                key: "core.team.create".into(),
                input: json!({"name": "Partner Team", "kind": "team", "company_id": 9001, "leads": [92]}),
            }],
        )
        .await?;
    require(
        partner_plan["valid"] == false,
        format!("trading partner plan must be refused, got {partner_plan}"),
    )?;
    let ambiguous_plan = plans
        .preview(
            db,
            &t1_authority,
            &[PlannedOperation {
                key: "core.person.create".into(),
                input: json!({"name": "Multi-company Contact", "kind": "human"}),
            }],
        )
        .await?;
    require(
        ambiguous_plan["valid"] == true,
        format!("contact create plan must succeed, got {ambiguous_plan}"),
    )?;

    let t2_token = app
        .user
        .login(db, "tenant2-wide@example.test", password)
        .await?
        .token;
    let t2_browser = {
        let client = db.get().await?;
        app.security.sessions.check(&**client, &t2_token).await?
    };
    db.release();
    let (t2_claims, t2_agent) =
        connect_full_access(db, &grants, &t2_browser, "Seated Tenant 2").await?;
    let t2_hello = plans
        .hello(db, &t2_agent, None)
        .await?
        .ok_or("tenant-2 hello returned None")?;
    require(
        t2_hello["work_company_id"] == 100
            && t2_agent.current_company().map(|id| id.get()) == Some(100),
        format!(
            "single-operating-company seated hello expected work_company_id 100, got {t2_hello}"
        ),
    )?;
    let t2_reachable = registry
        .read(db, &t2_agent, "core.company.reachable", &json!({}))
        .await?;
    let t2_ids: Vec<i64> = t2_reachable["result"]
        .as_array()
        .ok_or("tenant-2 core.company.reachable did not return an array")?
        .iter()
        .filter_map(|entry| entry["id"].as_i64())
        .collect();
    require(
        t2_ids == vec![100],
        format!("tenant-2 core.company.reachable expected [100], got {t2_ids:?}"),
    )?;
    let t2_authority = AgentPlan {
        grants: &grants,
        claims: &t2_claims,
    };
    let sole_plan = plans
        .preview(
            db,
            &t2_authority,
            &[
                PlannedOperation {
                    key: "core.person.create".into(),
                    input: json!({"name": "Sole-company Contact One", "kind": "human"}),
                },
                PlannedOperation {
                    key: "core.person.create".into(),
                    input: json!({"name": "Sole-company Contact Two", "kind": "human"}),
                },
            ],
        )
        .await?;
    require(
        sole_plan["valid"] == true && sole_plan["work_company_id"] == 100,
        format!("single-operating-company plan expected work_company_id 100, got {sole_plan}"),
    )?;
    // A deskless user (0 desks, all_desks=false) calling base.settings.company.set
    // is refused and must keep work_company_id null.
    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=2 AND user_id=93",
                &[],
            )
            .await?;
    }
    db.release();
    let no_desk_refusal = plans
        .preview(
            db,
            &t2_authority,
            &[PlannedOperation {
                key: "base.settings.company.set".into(),
                input: json!({"key": "datetime.time_zone", "value": "Asia/Kuala_Lumpur"}),
            }],
        )
        .await?;
    require(
        no_desk_refusal["valid"] == false && no_desk_refusal["work_company_id"].is_null(),
        format!("refused deskless step must keep work_company_id null, got {no_desk_refusal}"),
    )?;
    let switch_plan = plans
        .preview(
            db,
            &t2_authority,
            &[PlannedOperation {
                key: "core.agent.company.switch".into(),
                input: json!({"company_id": 100}),
            }],
        )
        .await?;
    require(
        switch_plan["work_company_id"].is_null(),
        format!("permission-reducing plan without desk must keep work_company_id null, got {switch_plan}"),
    )?;
    // Restore user 93's desk at company 100 for the archived-company checks.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,93,100)",
                &[],
            )
            .await?;
    }
    db.release();
    // Archived operating companies must not break active sole resolution or be
    // reported as the sole active workplace when no active company remains.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO companies(id,tenant_id,name,code,status) VALUES(9004,2,'Tenant 2 archived','t2_archived','archived')",
                &[],
            )
            .await?;
    }
    db.release();
    let with_archived_hello = plans
        .hello(db, &t2_agent, None)
        .await?
        .ok_or("tenant-2 hello with archived sibling returned None")?;
    let with_archived_plan = plans
        .preview(
            db,
            &t2_authority,
            &[PlannedOperation {
                key: "core.person.create".into(),
                input: json!({"name": "Active Beside Archived", "kind": "human"}),
            }],
        )
        .await?;
    require(
        with_archived_hello["work_company_id"] == 100
            && with_archived_plan["valid"] == true
            && with_archived_plan["work_company_id"] == 100,
        format!(
            "archived sibling must not block sole active company: hello={with_archived_hello}, plan={with_archived_plan}"
        ),
    )?;
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE companies SET status = 'archived' WHERE tenant_id = 2 AND id = 100",
                &[],
            )
            .await?;
    }
    db.release();
    let only_archived_agent = grants
        .seal(db, &t2_claims, "operating-company-walkthrough", None)
        .await
        .map_err(|error| format!("seal failed: {error:?}"))?;
    let only_archived_hello = plans
        .hello(db, &only_archived_agent, None)
        .await?
        .ok_or("tenant-2 hello with only archived companies returned None")?;
    let only_archived_plan = plans
        .preview(
            db,
            &t2_authority,
            &[PlannedOperation {
                key: "core.person.create".into(),
                input: json!({"name": "Only Archived Contact", "kind": "human"}),
            }],
        )
        .await?;
    require(
        only_archived_hello["work_company_id"] == 100
            && only_archived_plan["valid"] == true,
        format!(
            "archived seated desk stays readable: hello={only_archived_hello}, plan={only_archived_plan}"
        ),
    )?;
    {
        let client = db.get().await?;
        client
            .execute(
                "UPDATE companies SET status = 'active' WHERE tenant_id = 2 AND id = 100",
                &[],
            )
            .await?;
    }
    db.release();
    // Item 4b (#1209): Invite user form offers only operating companies (never
    // trading partners) and refuses a trading partner submitted directly.
    let admin_token = app
        .user
        .login(db, "admin@example.test", password)
        .await?
        .token;
    let admin_browser = {
        let client = db.get().await?;
        app.security.sessions.check(&**client, &admin_token).await?
    };
    db.release();
    let (admin_claims, _) =
        connect_full_access(db, &grants, &admin_browser, "Admin Invite Check").await?;
    let admin_authority = AgentPlan {
        grants: &grants,
        claims: &admin_claims,
    };
    // A person with desks in two companies, approved with a password and then
    // linked to the company that requires its own sign-in, which is their
    // default: nothing lands in the other company unless it is named.
    {
        let client = db.get().await?;
        client
            .batch_execute(
                "INSERT INTO persons(id,tenant_id,code,name,kind) OVERRIDING SYSTEM VALUE VALUES(9401,1,'WT-DESKS','Two desks','human'); \
                 INSERT INTO user_identities(id,kind,email,password_hash,last_tenant_id) OVERRIDING SYSTEM VALUE SELECT 94, kind, 'two-desks@example.test', password_hash, 1 FROM user_identities WHERE id = 4; \
                 INSERT INTO users(id,tenant_id,identity_id,name,person_id) VALUES(94,1,94,'Two desks',9401); \
                 INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,94,1),(1,94,2); \
                 UPDATE users SET last_desk_id=2 WHERE id=94; \
                 INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1, 94, id FROM roles WHERE tenant_id = 1 AND grant_all AND name = 'admin'",
            )
            .await?;
    }
    db.release();
    let desks_token = app
        .user
        .login(db, "two-desks@example.test", password)
        .await?
        .token;
    let desks_browser = {
        let client = db.get().await?;
        app.security.sessions.check(&**client, &desks_token).await?
    };
    db.release();
    let (desks_claims, desks_bearer) =
        connect_device(db, &grants, &desks_browser, "Two desks").await?;
    let withheld_name: String = {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO user_external_identities(tenant_id,provider_id,company_id,user_id,issuer,subject) SELECT 1,id,2,94,'https://example.test','two-desks' FROM user_identity_providers WHERE public_id='wt-sso'",
                &[],
            )
            .await?;
        client
            .query_one("SELECT name FROM companies WHERE tenant_id=1 AND id=2", &[])
            .await?
            .get(0)
    };
    db.release();
    let desks_ai = grants
        .seal(db, &desks_claims, "operating-company-walkthrough", None)
        .await
        .map_err(|error| format!("seal failed: {error:?}"))?;
    let hello = plans
        .hello(db, &desks_ai, None)
        .await?
        .ok_or("two-desk hello returned None")?;
    require(
        desks_ai.current_company().is_none()
            && hello.get("work_company_id").is_none()
            && hello["company_left_out"]["id"] == 2,
        format!("the withheld default company is not replaced: {hello}"),
    )?;
    let desks_authority = AgentPlan {
        grants: &grants,
        claims: &desks_claims,
    };
    let unnamed = [PlannedOperation {
        key: "base.authz_agent.role.create".into(),
        input: json!({"name": "Unnamed company role"}),
    }];
    let refused = plans.preview(db, &desks_authority, &unnamed).await?;
    let message = refused["results"][0]["error"]["fields"]["company_id"][0]
        .as_str()
        .unwrap_or("");
    require(
        refused["valid"] == false
            && refused["work_company_id"].is_null()
            && message.contains(&withheld_name)
            && message.contains("connect this app again"),
        format!("a write naming no company is refused with the next step: {refused}"),
    )?;
    let committed = plans
        .commit(db, &desks_ai, &desks_authority, &unnamed)
        .await;
    let written: i64 = {
        let client = db.get().await?;
        client
            .query_one(
                "SELECT count(*) FROM roles WHERE tenant_id=1 AND name='Unnamed company role'",
                &[],
            )
            .await?
            .get(0)
    };
    db.release();
    require(
        committed.is_err() && written == 0,
        format!("the refused write wrote {written} rows: {committed:?}"),
    )?;
    let named = [PlannedOperation {
        key: "base.authz_agent.role.create".into(),
        input: json!({"name": "Named company role", "company_id": 1}),
    }];
    plans
        .commit(db, &desks_ai, &desks_authority, &named)
        .await?;
    let written: i64 = {
        let client = db.get().await?;
        client
            .query_one(
                "SELECT count(*) FROM roles WHERE tenant_id=1 AND name='Named company role' AND company_id=1",
                &[],
            )
            .await?
            .get(0)
    };
    db.release();
    require(
        written == 1,
        "a write that names the other company is saved",
    )?;
    let zones = "SELECT count(*) FROM base_settings WHERE key='datetime.time_zone'";
    let zones_before = count(db, zones).await?;
    // A write that names the other company files its own records there.
    ACTIVITIES
        .set(app.services.get(bilibi_activity::SERVICE)?)
        .map_err(|_| "the activity owner is already bound")?;
    let note = |title: &str| PlannedOperation {
        key: "core.company.walkthrough_note.file".into(),
        input: json!({"company_id": 1, "title": title}),
    };
    plans
        .commit(db, &desks_ai, &desks_authority, &[note("Filed by name")])
        .await?;
    require(
        count(
            db,
            "SELECT count(*) FROM core_activities WHERE subject='Filed by name' AND company_id=1",
        )
        .await?
            == 1,
        "the activity is filed under the company the write names",
    )?;
    // A later step that names none does not follow the company another named.
    let mixed = [
        note("Refused with its plan"),
        PlannedOperation {
            key: "core.company.time_zone.set".into(),
            input: json!({"time_zone": "Asia/Kuala_Lumpur"}),
        },
    ];
    let refused = plans.preview(db, &desks_authority, &mixed).await?;
    require(
        refused["valid"] == false
            && refused["results"][0]["valid"] == true
            && refused["results"][1]["error"]["fields"]["company_id"][0]
                .as_str()
                .is_some_and(|message| message.contains(&withheld_name)),
        format!("only the step naming no company is refused: {refused}"),
    )?;
    require(
        plans
            .commit(db, &desks_ai, &desks_authority, &mixed)
            .await
            .is_err()
            && count(
                db,
                "SELECT count(*) FROM core_activities WHERE subject='Refused with its plan'",
            )
            .await?
                == 0
            && count(db, zones).await? == zones_before,
        "the refused plan wrote no row",
    )?;
    // Writes that default through the current company say which one is
    // withheld, and reach neither another company nor the whole tenant.
    for (key, input) in [
        (
            "core.company.time_zone.set",
            json!({"time_zone": "Asia/Kuala_Lumpur"}),
        ),
        (
            "base.authz_agent.role.create",
            json!({"name": "Unnamed company role"}),
        ),
    ] {
        let write = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let refused = plans.preview(db, &desks_authority, &write).await?;
        require(
            refused["valid"] == false
                && refused.to_string().contains(&withheld_name)
                && refused.to_string().contains("connect this app again"),
            format!("{key} without a company is refused with the next step: {refused}"),
        )?;
        require(
            plans
                .commit(db, &desks_ai, &desks_authority, &write)
                .await
                .is_err(),
            format!("{key} without a company is not committed"),
        )?;
    }
    require(
        count(db, zones).await? == zones_before
            && count(
                db,
                "SELECT count(*) FROM roles WHERE name='Unnamed company role'",
            )
            .await?
                == 0,
        "the refused writes wrote no row",
    )?;
    // The withheld company is still the connection's own: it stays open.
    let own = "SELECT version FROM companies WHERE tenant_id=1 AND id=2 AND status='active'";
    let version = count(db, own).await?;
    let suspend = [PlannedOperation {
        key: "core.company.company.change_status".into(),
        input: json!({"id": 2, "version": version, "operation": "suspend"}),
    }];
    let refused = plans.preview(db, &desks_authority, &suspend).await?;
    require(
        refused["valid"] == false
            && refused
                .to_string()
                .contains("Switch desk to suspend or archive this company."),
        format!("the connection may not suspend its own company: {refused}"),
    )?;
    require(
        plans
            .commit(db, &desks_ai, &desks_authority, &suspend)
            .await
            .is_err()
            && count(db, own).await? == version,
        "the withheld company stays active",
    )?;
    // Writes that are tenant-wide, or name the company another way, pass.
    let storage = std::env::current_dir()?.join("data/artifacts");
    std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
        .create(&storage)?;
    db.get()
        .await?
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('artifacts.storage_root',0,'global',0,$1,false)",
            &[&json!(storage)],
        )
        .await?;
    db.release();
    let slots = json!({"body": "Welcome to {{site_title}}."});
    let operating_name: String = {
        let client = db.get().await?;
        client
            .query_one("SELECT name FROM companies WHERE tenant_id=1 AND id=1", &[])
            .await?
            .get(0)
    };
    db.release();
    for (key, input) in [
        (
            "core.team.create",
            json!({"name": "Team, company omitted", "leads": [94]}),
        ),
        (
            "core.team.create",
            json!({"name": "Team, company null", "company_id": null, "leads": [94]}),
        ),
        (
            "base.templates.template.publish",
            json!({"key": "core.portal.welcome_notice", "language": "en", "revision": 0, "slots": slots}),
        ),
        (
            "base.templates.template.publish",
            json!({"key": "core.portal.welcome_notice", "language": "en", "company_id": null, "revision": 1, "slots": slots}),
        ),
        (
            "core.affiliation.create",
            json!({"person_id": 9401, "company": operating_name, "title": "By name"}),
        ),
        (
            "core.affiliation.create",
            json!({"person_id": 9401, "organisation_id": 1, "title": "By old name"}),
        ),
    ] {
        plans
            .commit(
                db,
                &desks_ai,
                &desks_authority,
                &[PlannedOperation {
                    key: key.into(),
                    input: input.clone(),
                }],
            )
            .await
            .map_err(|error| format!("{key} {input} was refused: {error:?}"))?;
    }
    require(
        count(
            db,
            "SELECT count(*) FROM core_teams WHERE name LIKE 'Team, company %' AND company_id IS NULL",
        )
        .await?
            == 2,
        "both teams are saved without a company",
    )?;
    // A refused target names the required sign-in only where that refused it.
    let consent_hint =
        async |db: &mut bilibi_database::Db, scope: &Scope, company: i64| match registry
            .read_for_door(
                db,
                scope,
                "core.consent.for_person",
                &json!({"person_id": 9401, "company_id": company}),
            )
            .await
        {
            Err(DoorError::MissingCapability { details, .. }) => Ok(details.hint),
            other => Err(format!("company {company} consent is refused: {other:?}")),
        };
    let hint = consent_hint(db, &desks_ai, 2).await?;
    require(
        hint == format!("{withheld_name} requires its own sign-in. Ask the person to sign in to Bilibi through that company, then connect this app again."),
        format!("a refused target in that company says so: {hint}"),
    )?;
    let (_, roleless_ai) = connect_full_access(db, &grants, &one_scope, "No consent role").await?;
    for (ai, company, case) in [
        (&desks_ai, 9001, "a trading partner target"),
        (&roleless_ai, 2, "a missing role"),
    ] {
        let hint = consent_hint(db, ai, company).await?;
        require(
            !hint.contains("sign in") && !hint.contains("sign-in"),
            format!("{case} does not mention company sign-in: {hint}"),
        )?;
    }
    let router_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(router_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    let listed = call_read(&address, &desks_bearer, "base.authz_agent.role.list").await?;
    require(
        listed["company_left_out"]["name"] == withheld_name.as_str(),
        format!("a read answers and says which company was left out: {listed}"),
    )?;
    let (status, html) = exchange(&address, &one, "/imports").await?;
    require(
        status != 403
            && html.contains("id=\"app-sidebar\"")
            && !html.contains("id=\"error-forbidden\""),
        format!("a one-company role with no desk was refused at /imports ({status})"),
    )?;
    let (invite_status, invite_html) = exchange(&address, &admin_token, "/users/invite").await?;
    require(
        invite_status == 200
            && invite_html.contains("invitation-company")
            && invite_html.contains(&operating_name)
            && !invite_html.contains("Walkthrough partner")
            && !invite_html.contains("wt_partner"),
        format!(
            "/users/invite must offer operating company {operating_name:?} and exclude trading partner (status={invite_status})"
        ),
    )?;
    let partner_invite = plans
        .preview(
            db,
            &admin_authority,
            &[PlannedOperation {
                key: "core.user.invitation.create".into(),
                input: json!({
                    "name": "Partner Desk Attempt",
                    "email": "partner-desk@example.test",
                    "company_id": 9001,
                    "roles": [],
                }),
            }],
        )
        .await?;
    let partner_invite_err = partner_invite["results"][0]["error"]["fields"]["company_id"]
        .as_array()
        .and_then(|messages| messages.first())
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    require(
        partner_invite["valid"] == false && partner_invite_err.contains("trading partner"),
        format!(
            "inviting a member into a trading partner must fail on company_id, got {partner_invite}"
        ),
    )?;
    let operating_invite = plans
        .preview(
            db,
            &admin_authority,
            &[PlannedOperation {
                key: "core.user.invitation.create".into(),
                input: json!({
                    "name": "Operating Desk Invite",
                    "email": "operating-desk@example.test",
                    "company_id": 1,
                    "roles": [],
                }),
            }],
        )
        .await?;
    require(
        operating_invite["valid"] == true,
        format!(
            "inviting a member into operating company 1 must preview valid, got {operating_invite}"
        ),
    )?;
    for (key, input) in [
        (
            "base.bulk_data.import.load",
            json!({"record_type": "core/person.contacts", "columns": ["name"], "rows": [["Bulk contact"]]}),
        ),
        (
            "base.bulk_data.export.start",
            json!({"record_type": "core/person.contacts", "filter": "{}", "columns": ["name"]}),
        ),
    ] {
        plans
            .commit(
                db,
                &desks_ai,
                &desks_authority,
                &[PlannedOperation {
                    key: key.into(),
                    input: input.clone(),
                }],
            )
            .await
            .map_err(|error| format!("{key} {input} was refused: {error:?}"))?;
    }
    println!(
        "operating companies: no desk, one company, tenant-wide, partner, other tenant, deleted, company 0, sso, invite workplaces"
    );
    // A notification about a record of the withheld company keeps its title and
    // page from a connection that may not open that record.
    let team: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO core_teams(tenant_id,name,kind,company_id) VALUES(1,'Withheld company team','team',2) RETURNING id",
            &[],
        )
        .await?
        .get(0);
    db.release();
    let page = format!("/teams/{team}");
    db.get()
        .await?
        .execute(
            "INSERT INTO notifications(tenant_id,user_id,type,title,url) VALUES(1,94,'generic','About the withheld company team',$1)",
            &[&page],
        )
        .await?;
    db.release();
    let told = call_read(&address, &desks_bearer, "core.user.notification.list").await?;
    let notice = &told["result"]["notifications"][0];
    require(
        notice["id"].is_i64() && notice.get("title").is_none() && notice.get("path").is_none(),
        format!("a withheld company's record is not named to the connection: {told}"),
    )?;
    db.get()
        .await?
        .execute("DELETE FROM user_external_identities WHERE user_id=94", &[])
        .await?;
    db.release();
    let told = call_read(&address, &desks_bearer, "core.user.notification.list").await?;
    let notice = &told["result"]["notifications"][0];
    require(
        notice["title"] == "About the withheld company team" && notice["path"] == page.as_str(),
        format!("a connection that may open the record reads its title and page: {told}"),
    )?;

    db.get()
        .await?
        .batch_execute(
            "UPDATE users SET all_desks=true WHERE tenant_id=1 AND id IN (4,94);
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,94,9001),(1,92,9001);
             INSERT INTO authz_identity_policies(tenant_id,source,company_id,role_ids)
             SELECT 1,'walkthrough-desk',9001,ARRAY[role_id] FROM principal_roles
             WHERE tenant_id=1 AND user_id=94 LIMIT 1;
             INSERT INTO authz_identity_roles(tenant_id,source,user_id,role_id)
             SELECT 1,source,account,unnest(role_ids) FROM authz_identity_policies
             CROSS JOIN unnest(ARRAY[4,92,94]) AS account
             WHERE tenant_id=1 AND source='walkthrough-desk';",
        )
        .await?;
    db.release();
    let connection = "b".repeat(32);
    let client = db.get().await?;
    let scim_provider: i64 = client.query_one(
        "INSERT INTO user_identity_providers(tenant_id,company_id,public_id,configured_by,method)
         VALUES(1,9001,$1,4,'oidc') RETURNING id",
        &[&connection],
    ).await?.get(0);
    let scim_token = "a".repeat(64);
    let settings = app
        .services
        .get::<bilibi_base::settings::Settings>("base/settings.store")?;
    let sealed = settings.seal_owned(
        "core/user.scim.token",
        1,
        scim_provider,
        &json!({"token":scim_token}),
    )?;
    let runtime = settings.seal_owned(
        "core/user.sso.connection",
        1,
        scim_provider,
        &json!({"configuration":bilibi_core::user::IdentityConfiguration::default()}),
    )?;
    client.execute(
        "UPDATE user_identity_providers SET sealed_scim_token=$2,sealed_runtime=$3 WHERE tenant_id=1 AND id=$1",
        &[&scim_provider, &sealed, &runtime],
    ).await?;
    client.execute(
        "INSERT INTO authz_identity_policies(tenant_id,source,company_id,role_ids) VALUES(1,$1,9001,'{}')",
        &[&format!("core.user.scim.{scim_provider}")],
    ).await?;
    db.release();
    let removal_token = app
        .user
        .login(db, "two-desks@example.test", password)
        .await?
        .token;
    for remaining_staff in [true, false] {
        let client = db.get().await?;
        if !remaining_staff {
            client
                .batch_execute(
                    "DELETE FROM user_desks WHERE tenant_id=1 AND user_id=92 AND company_id=9001;
                     INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,94,9001);",
                )
                .await?;
        }
        client
            .execute(
                "UPDATE users SET last_desk_id=9001 WHERE tenant_id=1 AND id IN (92,94)",
                &[],
            )
            .await?;
        db.release();
        app.user
            .set_desk(db, &admin_browser, 9001, 94, false)
            .await?;

        let client = db.get().await?;
        let states = client
            .query(
                "SELECT last_desk_id, EXISTS(SELECT 1 FROM authz_identity_roles r
                 WHERE r.tenant_id=u.tenant_id AND r.user_id=u.id AND r.source='walkthrough-desk')
                 FROM users u WHERE u.tenant_id=1 AND u.id IN (92,94) ORDER BY u.id",
                &[],
            )
            .await?;
        let session = app.security.sessions.check(&**client, &removal_token).await;
        let session_matches = if remaining_staff {
            session.is_ok()
        } else {
            matches!(session, Err(Error::Unauthorized))
        };
        require(
            states.len() == 2 && states.iter().all(|state| {
                state.get::<_, Option<i64>>(0) == remaining_staff.then_some(9001)
                    && state.get::<_, bool>(1) == remaining_staff
            })
                && session_matches
                && bilibi_company::is_operating_in(&**client, 1, 9001).await? == remaining_staff,
            format!("desk removal preserves access only while someone staffs the customer (remaining staff: {remaining_staff})"),
        )?;
        require(
            app.security.sessions.check(&**client, &wide).await.is_ok() == remaining_staff
                && app.security.sessions.check(&**client, &admin_token).await.is_ok(),
            "workplace closure revokes the affected All desks session and preserves the acting administrator session",
        )?;
        require(
            client.query_opt(
                "SELECT 1 FROM authz_identity_roles WHERE tenant_id=1 AND source='walkthrough-desk' AND user_id=4",
                &[],
            ).await?.is_some() == remaining_staff,
            "the acting administrator loses the workplace provider role when the workplace closes",
        )?;
        db.release();
    }
    let result = app
        .user
        .scim_request(
            db,
            bilibi_core::user::ScimRequest {
                connection: &connection,
                bearer: &scim_token,
                method: "POST",
                resource: "Users",
                id: None,
                query: &Default::default(),
                body: json!({
                    "schemas":["urn:ietf:params:scim:schemas:core:2.0:User"],
                    "userName":"closed-workplace@example.test",
                    "displayName":"Closed workplace"
                }),
            },
        )
        .await;
    require(
        matches!(result, Err(error) if error.status == 403),
        "SCIM cannot reopen the closed workplace",
    )?;

    db.get().await?.batch_execute(
        "INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,94,9001);
         INSERT INTO authz_identity_roles(tenant_id,source,user_id,role_id)
         SELECT 1,source,92,unnest(role_ids) FROM authz_identity_policies
         WHERE tenant_id=1 AND source='walkthrough-desk';
         UPDATE companies SET status='archived' WHERE tenant_id=1 AND id=9001;
         INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,company_id,authentication_authority)
         VALUES(repeat('e',64),1,4,'expired-csrf',now()-interval '1 day',9001,'portable');",
    ).await?;
    db.release();
    app.user.remove_membership(db, &admin_browser, 94).await?;
    let client = db.get().await?;
    require(
        !bilibi_company::is_operating_in(&**client, 1, 9001).await?
            && client.query_opt(
                "SELECT 1 FROM authz_identity_roles WHERE tenant_id=1 AND source='walkthrough-desk' AND user_id=92",
                &[],
            ).await?.is_none(),
        "deleting the last staffed membership at an archived workplace revokes the other account's provider role",
    )?;
    require(
        app.security.sessions.check(&**client, &admin_token).await.is_ok(),
        "an expired session at the closed workplace does not revoke the administrator's live session",
    )?;
    Ok(())
}
