//! Real delegated company-setting walkthrough on a disposable migrated database.
//!
//! Proves that:
//! (a) a customer-tenant company administrator without `base.settings.global.manage`
//!     or `base.settings.company.manage` who holds a module's declared
//!     `manage_capability` and a desk in Company 100 CAN view and update that
//!     module's company-scoped plain setting and encrypted secret on
//!     `/system/settings` and via `base.settings_editor.company.{list,set,restore}`
//!     (masked on read, write-only on save, `[REDACTED]` in `base_audit_mutations`),
//! (b) the same user is REFUSED on global settings, tenant settings,
//!     non-delegated company settings, other modules' delegated settings,
//!     withheld `editor.capability` fields, sibling companies without a
//!     desk/grant, cross-tenant companies, forged secret reveals, and writes
//!     into archived companies,
//! (c) desk or capability revocation immediately blocks further reads and writes,
//! (d) platform operators with `base.settings.global.manage` keep full access.
use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry, Reviews,
};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_base::{
    party_ids::OrganisationId,
    settings::{Definition, Editor, ScopeKind, Setting, ValueType, DEFINITIONS},
};
use bilibi_database::Error;
use bilibi_module_registry::{Contribution, Layer, Module, Provenance};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::{
    page::{LiveInput, LiveRequest, PageRequest, PageService},
    SECRET_MASK,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::Write,
    process::{Command, Stdio},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const ALPHA_MODULE: &str = "extensions/company_settings_alpha";
const BETA_MODULE: &str = "extensions/company_settings_beta";

const ALPHA_MANAGE: &str = "alpha.invoicing.settings.manage";
const ALPHA_EXTRA: &str = "alpha.invoicing.extra.manage";
const BETA_MANAGE: &str = "beta.fulfilment.settings.manage";

const ALPHA_ENDPOINT: &str = "walkthrough.alpha.endpoint";
const ALPHA_SECRET: &str = "walkthrough.alpha.client_secret";
const ALPHA_RESTRICTED: &str = "walkthrough.alpha.extra_limit";
const BETA_SETTING: &str = "walkthrough.beta.warehouse_code";
const OPERATOR_COMPANY_ONLY: &str = "walkthrough.operator_only.company_flag";
const GLOBAL_SETTING: &str = "walkthrough.operator_only.global_banner";

const SUBMITTED_SECRET: &str = "delegated-company-secret-must-never-leak";

macro_rules! alpha_prov {
    () => {
        Provenance {
            module: ALPHA_MODULE,
            source: file!(),
            line: line!(),
        }
    };
}
macro_rules! beta_prov {
    () => {
        Provenance {
            module: BETA_MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Module {
        id: ALPHA_MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/authz", "base/settings", "base/settings_editor"],
        migrations: &[],
        services: &[],
    }
}
inventory::submit! {
    Module {
        id: BETA_MODULE,
        layer: Layer::Extensions,
        dependencies: &["base/authz", "base/settings", "base/settings_editor"],
        migrations: &[],
        services: &[],
    }
}

inventory::submit! { Contribution::new(VOCABULARY, "company_settings_alpha.vocab", alpha_prov!(), &VocabularyContribution {
    domains: &["alpha"],
    verbs: &["manage"],
    capabilities: &[
        CapabilityDefinition::company(ALPHA_MANAGE),
        CapabilityDefinition::tenant(ALPHA_EXTRA),
    ],
    roles: &[
        RoleDefinition {
            code: "tenant_owner",
            name: "Tenant Owner",
            description: "Extension of Tenant Owner for walkthrough",
            grant_all: false,
            capabilities: &[ALPHA_MANAGE, ALPHA_EXTRA],
        },
        RoleDefinition::staff(&[ALPHA_MANAGE]),
    ],
    system_principals: &[],
}) }

inventory::submit! { Contribution::new(VOCABULARY, "company_settings_beta.vocab", beta_prov!(), &VocabularyContribution {
    domains: &["beta"],
    verbs: &["manage"],
    capabilities: &[CapabilityDefinition::tenant(BETA_MANAGE)],
    roles: &[],
    system_principals: &[],
}) }

inventory::submit! { Contribution::new(DEFINITIONS, ALPHA_ENDPOINT, alpha_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Global, ScopeKind::Tenant, ScopeKind::Company],
    default: || json!("https://sandbox-einvoice.example.invalid"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "E-Invoicing",
        label: "Alpha gateway endpoint",
        help: "Submission endpoint for this company.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(ALPHA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, ALPHA_SECRET, alpha_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || Value::Null,
    nullable: true,
    encrypted: true,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "E-Invoicing",
        label: "Alpha client secret",
        help: "Write-only client credential for this company.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(ALPHA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, ALPHA_RESTRICTED, alpha_prov!(), &Definition {
    value_type: ValueType::Integer,
    scopes: &[ScopeKind::Company],
    default: || json!(25),
    nullable: false,
    encrypted: false,
    minimum: Some(1.0),
    maximum: Some(500.0),
    validator: None,
    editor: Some(Editor {
        group: "E-Invoicing",
        label: "Alpha extra batch limit",
        help: "Requires both the module manage capability and an extra field capability.",
        capability: Some(ALPHA_EXTRA),
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(ALPHA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, BETA_SETTING, beta_prov!(), &Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || json!("WH-DEFAULT"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Fulfilment",
        label: "Beta warehouse code",
        help: "Belongs to another module.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
}.manage_capability(BETA_MANAGE)) }

inventory::submit! { Contribution::new(DEFINITIONS, OPERATOR_COMPANY_ONLY, alpha_prov!(), &Setting::Definition(Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Company],
    default: || json!("operator-default"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Platform",
        label: "Operator-only company flag",
        help: "Omits manage_capability, so it defaults to operator-only.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }

inventory::submit! { Contribution::new(DEFINITIONS, GLOBAL_SETTING, alpha_prov!(), &Setting::Definition(Definition {
    value_type: ValueType::String,
    scopes: &[ScopeKind::Global],
    default: || json!("global-default"),
    nullable: false,
    encrypted: false,
    minimum: None,
    maximum: None,
    validator: None,
    editor: Some(Editor {
        group: "Platform",
        label: "Global banner text",
        help: "Installation-wide operator setting.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }

struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}

fn company_set(company_id: Option<i64>, key: &str, value: &str) -> PlannedOperation {
    let mut input = json!({"key": key, "value": value});
    if let Some(id) = company_id {
        input["company_id"] = json!(id);
    }
    PlannedOperation {
        key: "base.settings_editor.company.set".into(),
        input,
    }
}

fn company_restore(company_id: Option<i64>, key: &str) -> PlannedOperation {
    let mut input = json!({"key": key});
    if let Some(id) = company_id {
        input["company_id"] = json!(id);
    }
    PlannedOperation {
        key: "base.settings_editor.company.restore".into(),
        input,
    }
}

async fn http_get(
    addr: &str,
    path: &str,
    cookie_token: &str,
) -> Result<(u16, String), Box<dyn std::error::Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nCookie: {}={cookie_token}\r\nConnection: close\r\n\r\n",
        bilibi_web::STAFF_COOKIE
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?;
    Ok((status, body.to_owned()))
}

fn ensure(condition: bool, message: &str) -> Result<(), Box<dyn std::error::Error>> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_COMPANY_SETTINGS_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_COMPANY_SETTINGS_DEMO=disposable and DATABASE_URL to a disposable migrated database".into());
    }
    let db_url = std::env::var("DATABASE_URL")?;
    let pool = bilibi_database_pool::pool(&db_url)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let origin = format!("http://{addr}");
    let app = bilibi_web::App::new(&pool, &origin)?;
    let router_app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(router_app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });

    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let step_up = app
        .services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/settings_editor.pages")?;
    grants.reconcile(db).await?;

    // Arrange customer Tenant 2:
    // - Company 100: active ("Private other-tenant company"), desk + company-scoped ALPHA_MANAGE grant
    // - Company 101: active sibling ("Sibling Branch"), NO desk and NO company-scoped grant
    // - Company 102: archived ("Archived Branch"), desk + company-scoped ALPHA_MANAGE grant
    let alpha_role_id: i64 = {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO companies(id,tenant_id,name,code,status,email,phone,tax_id,revenue) VALUES \
                 (101,2,'Sibling Branch','sibling_branch','active','sibling@example.test','+60 12 000 101','SIB-101',1000), \
                 (102,2,'Archived Branch','archived_branch','archived','archived@example.test','+60 12 000 102','ARC-102',1000) \
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO persons(id,tenant_id,code,name,kind,email) VALUES(50,2,'other_manager','Other Manager','human','manager@other.example.test') ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO person_affiliations(id,tenant_id,person_id,organisation_id,title,work_email) VALUES(50,2,50,100,'Finance Admin','manager@other.example.test') ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        client
            .execute(
                "UPDATE users SET person_id=50 WHERE tenant_id=2 AND id=5",
                &[],
            )
            .await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(2,50,100),(2,50,102) ON CONFLICT DO NOTHING",
                &[],
            )
            .await?;
        let role_id: i64 = client
            .query_one(
                "INSERT INTO roles(tenant_id,name,grant_all) VALUES(2,'Alpha E-Invoice Admin',false) RETURNING id",
                &[],
            )
            .await?
            .get(0);
        client
            .execute(
                "INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,$1,$2)",
                &[&role_id, &ALPHA_MANAGE],
            )
            .await?;
        client
            .execute(
                "INSERT INTO principal_roles(tenant_id,user_id,role_id,company_id) VALUES(2,5,$1,100),(2,5,$1,102)",
                &[&role_id],
            )
            .await?;
        role_id
    };

    let delegated_login = app
        .user
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let operator_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;

    let delegated = app.security.guard(db, &delegated_login.token).await?;
    let operator = app.security.guard(db, &operator_login.token).await?;
    ensure(
        delegated.current_company() == Some(OrganisationId::new(100)?),
        "delegated company admin should have Company 100 as current workplace",
    )?;
    let delegated_browser = Browser {
        app: &app,
        token: &delegated_login.token,
    };

    // 1. Unauthorized user without GLOBAL_MANAGE or delegated capability gets 403.
    let (viewer_status, _) = http_get(&addr, "/system/settings", &viewer_login.token).await?;
    ensure(
        viewer_status == 403,
        "viewer without GLOBAL_MANAGE or delegated capability must receive HTTP 403",
    )?;
    println!("ok  viewer without delegated capability is refused /system/settings (HTTP 403)");

    // 2. Platform operator keeps full access across Global and Company scopes.
    let (op_status, op_html) = http_get(
        &addr,
        "/system/settings?search=Global%20banner%20text",
        &operator_login.token,
    )
    .await?;
    ensure(
        op_status == 200
            && op_html.contains("Global banner text")
            && op_html.contains("This tenant"),
        &format!("platform operator must retain Global and This tenant access on /system/settings (got HTTP {op_status})"),
    )?;
    let op_company_list = registry
        .read(
            db,
            &operator,
            "base.settings_editor.company.list",
            &json!({"company_id": 1}),
        )
        .await?;
    let op_keys: Vec<&str> = op_company_list["result"]["settings"]
        .as_array()
        .ok_or("missing operator company settings")?
        .iter()
        .filter_map(|s| s["key"].as_str())
        .collect();
    ensure(
        op_keys.contains(&OPERATOR_COMPANY_ONLY)
            && op_keys.contains(&ALPHA_ENDPOINT)
            && op_keys.contains(&ALPHA_SECRET)
            && op_keys.contains(&ALPHA_RESTRICTED)
            && op_keys.contains(&BETA_SETTING),
        "platform operator must still see all company settings including non-delegated ones",
    )?;
    println!("ok  platform operator keeps full access to Global, Tenant and non-delegated Company settings");

    // 3. Delegated company admin opens /system/settings?company=100&module=... (HTTP 200)
    //    and sees ONLY their module's permitted company settings.
    let (status, html) = http_get(
        &addr,
        "/system/settings?company=100&module=extensions/company_settings_alpha",
        &delegated_login.token,
    )
    .await?;
    ensure(
        status == 200,
        "delegated company admin must receive HTTP 200 on /system/settings",
    )?;
    ensure(
        html.contains("Alpha gateway endpoint") && html.contains("Alpha client secret"),
        "delegated company admin must see their module's company settings",
    )?;
    ensure(
        !html.contains("Beta warehouse code")
            && !html.contains("Operator-only company flag")
            && !html.contains("Global banner text")
            && !html.contains("Alpha extra batch limit")
            && !html.contains("This tenant")
            && !html.contains("Sibling Branch")
            && !html.contains("Archived Branch")
            && !html.contains("company-settings-withheld")
            && !html.contains("Show stored value"),
        "delegated company admin HTML leaked unauthorized scopes, settings, or secret reveal",
    )?;
    println!(
        "ok  delegated company admin sees only permitted company settings on /system/settings"
    );

    // 4. Explicit URL attempts for Global, Tenant, Sibling Company 101, and Cross-Tenant Company 1 refuse cleanly.
    for (bad_query, expected_error) in [
        (
            "company=global",
            "You do not have permission to manage platform settings.",
        ),
        (
            "company=tenant",
            "You do not have permission to manage platform settings.",
        ),
        (
            "company=101",
            "You do not have permission to manage this company&#39;s settings.",
        ),
        (
            "company=1",
            "You do not have permission to manage this company&#39;s settings.",
        ),
        (
            "company=102",
            "This company is archived and read-only, so its settings were not changed.",
        ),
    ] {
        let (st, body) = http_get(
            &addr,
            &format!("/system/settings?{bad_query}"),
            &delegated_login.token,
        )
        .await?;
        ensure(
            st == 200
                && body.contains(expected_error)
                && !body.contains("Global banner text")
                && !body.contains("Sibling Branch"),
            &format!("query ?{bad_query} did not refuse with expected message"),
        )?;
    }
    println!(
        "ok  global, tenant, sibling, cross-tenant and archived URLs refuse on /system/settings"
    );

    // 5. LiveState edits on /system/settings: plain setting + write-only encrypted secret + forged reveal/writes.
    let empty_path = HashMap::new();
    let mount_query = HashMap::from([("company".to_owned(), "100".to_owned())]);
    let mut live = pages
        .0
        .mount(PageRequest {
            db,
            operation: "global",
            scope: Some(&delegated),
            path: &empty_path,
            query: &mount_query,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("expected live state on /system/settings")?;

    live.update(LiveRequest {
        db,
        scope: &delegated,
        credential: &delegated_login.token,
        input: LiveInput::Event(&json!({"type": "edit_setting", "key": ALPHA_ENDPOINT})),
    })
    .await?;
    let saved_plain = live
        .update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "save_settings",
                format!("settings[{ALPHA_ENDPOINT}]"): "https://live-einvoice.example.invalid"
            })),
        })
        .await?;
    ensure(
        saved_plain.notice == "1 setting updated."
            && saved_plain
                .html
                .contains("https://live-einvoice.example.invalid"),
        "delegated company admin plain setting save failed on /system/settings",
    )?;

    live.update(LiveRequest {
        db,
        scope: &delegated,
        credential: &delegated_login.token,
        input: LiveInput::Event(&json!({"type": "clear-flash"})),
    })
    .await?;
    live.update(LiveRequest {
        db,
        scope: &delegated,
        credential: &delegated_login.token,
        input: LiveInput::Event(&json!({"type": "edit_setting", "key": ALPHA_SECRET})),
    })
    .await?;
    let saved_secret = live
        .update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "save_secret_setting",
                format!("settings[{ALPHA_SECRET}]"): SUBMITTED_SECRET
            })),
        })
        .await?;
    ensure(
        saved_secret.notice == "1 setting updated."
            && saved_secret.html.contains(SECRET_MASK)
            && !saved_secret.html.contains(SUBMITTED_SECRET)
            && !saved_secret.html.contains("Show stored value")
            && saved_secret.events.is_empty(),
        "saved company secret must render masked, write-only, and never echo plaintext",
    )?;

    // Forged secret reveal attempt must be refused and audited without plaintext.
    let forged_reveal = live
        .update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "request_secret_reveal",
                "key": ALPHA_SECRET
            })),
        })
        .await?;
    ensure(
        forged_reveal.notice == "Stored value cannot be shown."
            && forged_reveal.events.is_empty()
            && !forged_reveal.html.contains(SUBMITTED_SECRET),
        "forged secret reveal must be refused with no reveal event",
    )?;

    // Forged save attempts for another module's setting, non-delegated setting, or withheld field must do nothing.
    for forbidden_key in [
        BETA_SETTING,
        OPERATOR_COMPANY_ONLY,
        ALPHA_RESTRICTED,
        GLOBAL_SETTING,
    ] {
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "clear-flash"})),
        })
        .await?;
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({"type": "edit_setting", "key": forbidden_key})),
        })
        .await?;
        let attempt = live
            .update(LiveRequest {
                db,
                scope: &delegated,
                credential: &delegated_login.token,
                input: LiveInput::Event(&json!({
                    "type": "save_settings",
                    format!("settings[{forbidden_key}]"): "forged-value"
                })),
            })
            .await?;
        ensure(
            attempt.notice.is_empty() || attempt.notice == "No changes to save.",
            "forged save of unauthorized setting key must not write",
        )?;
    }

    // Verify encrypted storage and redacted mutation audit + refused reveal action audit in DB.
    {
        let client = db.get().await?;
        let stored = client
            .query_one(
                "SELECT value::text, is_encrypted FROM base_settings WHERE tenant_id=2 AND scope_type='company' AND scope_id=100 AND key=$1",
                &[&ALPHA_SECRET],
            )
            .await?;
        let raw_cipher: String = stored.get(0);
        let is_encrypted: bool = stored.get(1);
        ensure(
            is_encrypted && !raw_cipher.contains(SUBMITTED_SECRET),
            "stored company secret must be encrypted in base_settings",
        )?;
        let audit_rows = client
            .query(
                "SELECT actor_type, actor_id, event, old_values::text, new_values::text, new_values->>'scope', new_values->>'scope_id' FROM base_audit_mutations WHERE tenant_id=2 AND auditable_type='base/settings' ORDER BY id",
                &[],
            )
            .await?;
        ensure(
            audit_rows.len() >= 2,
            "expected mutation audit rows for plain and secret saves",
        )?;
        for row in &audit_rows {
            let actor_type: String = row.get(0);
            let actor_id: i64 = row.get(1);
            let event: String = row.get(2);
            let old_text: Option<String> = row.get(3);
            let new_text: Option<String> = row.get(4);
            let scope_type: Option<String> = row.get(5);
            let scope_id: Option<String> = row.get(6);
            ensure(
                actor_type == "user"
                    && actor_id == 5
                    && event == "created"
                    && scope_type.as_deref() == Some("company")
                    && scope_id.as_deref() == Some("100"),
                "mutation audit row must record actor user:5 and company:100",
            )?;
            ensure(
                !old_text
                    .as_deref()
                    .unwrap_or_default()
                    .contains(SUBMITTED_SECRET)
                    && !new_text
                        .as_deref()
                        .unwrap_or_default()
                        .contains(SUBMITTED_SECRET),
                "mutation audit row leaked secret plaintext",
            )?;
        }
        ensure(
            audit_rows.iter().any(|row| {
                row.get::<_, Option<String>>(4)
                    .unwrap_or_default()
                    .contains("[REDACTED]")
            }),
            "secret mutation audit row must record [REDACTED]",
        )?;
        let reveal_audits: i64 = client
            .query_one(
                "SELECT count(*) FROM base_audit_actions WHERE tenant_id=2 AND actor_type='user' AND actor_id=5 AND event='settings.secret.reveal' AND payload->>'result'='refused' AND payload->>'scope_type'='company' AND payload->>'scope_id'='100'",
                &[],
            )
            .await?
            .get(0);
        ensure(
            reveal_audits == 1,
            "forged reveal attempt must record refused audit action",
        )?;
    }
    println!("ok  LiveState plain + secret updates persist encrypted and audit with [REDACTED]");

    // 6. Agent operation contracts (`base.settings_editor.company.{list,set,restore}`) + MCP review card probe.
    let listed = registry
        .read(
            db,
            &delegated,
            "base.settings_editor.company.list",
            &json!({"company_id": 100}),
        )
        .await?;
    ensure(
        !listed.to_string().contains(SUBMITTED_SECRET),
        "company.list leaked secret plaintext",
    )?;
    let listed_keys: Vec<&str> = listed["result"]["settings"]
        .as_array()
        .ok_or("missing settings array")?
        .iter()
        .filter_map(|s| s["key"].as_str())
        .collect();
    ensure(
        listed_keys == vec![ALPHA_SECRET, ALPHA_ENDPOINT]
            || listed_keys == vec![ALPHA_ENDPOINT, ALPHA_SECRET],
        "company.list must return only ALPHA_ENDPOINT and ALPHA_SECRET for delegated admin",
    )?;
    let secret_item = listed["result"]["settings"]
        .as_array()
        .and_then(|s| s.iter().find(|item| item["key"] == ALPHA_SECRET))
        .ok_or("missing ALPHA_SECRET in company.list")?;
    ensure(
        secret_item["value"].is_null()
            && secret_item["secret"] == true
            && secret_item["secret_is_set"] == true
            && secret_item["set_supported"] == false,
        "company.list must mask stored secret as null and mark set_supported=false",
    )?;

    // Encrypted Set over agent preview/commit/review_entries must refuse without echoing secret.
    let secret_ops = [company_set(None, ALPHA_SECRET, SUBMITTED_SECRET)];
    let secret_preview = plans.preview(db, &delegated_browser, &secret_ops).await?;
    ensure(
        secret_preview["valid"] == false
            && !secret_preview.to_string().contains(SUBMITTED_SECRET)
            && secret_preview["results"][0]["error"]["fields"]["key"]
                .to_string()
                .contains("/system/settings"),
        "company.set preview must refuse encrypted setting without echoing secret",
    )?;

    // MCP review_entries + Node review-card probe for base.settings_editor.company.set
    let agent_access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = agent_access
        .start_device(db, CLIENT_ID, "Company settings walkthrough")
        .await?;
    agent_access
        .decide(db, &delegated, &device.user_code, Decision::Approve)
        .await?;
    let connection = agent_access
        .list_connections(db, &delegated)
        .await?
        .into_iter()
        .next()
        .ok_or("device approval did not create connection")?;
    let claims = agent_access
        .review_claims(
            db,
            &delegated,
            connection.id,
            delegated.tenant(),
            delegated.user(),
        )
        .await?;
    let agent_scope = agent_access
        .seal(db, &claims, "company-settings-walkthrough", None)
        .await?;
    let plain_draft = company_set(
        None,
        ALPHA_ENDPOINT,
        "https://agent-einvoice.example.invalid",
    );
    let Outcome::Reply(reply) = mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(Session {
            scope: &agent_scope,
            authority: &delegated_browser,
            step_up: &step_up,
            reviews: &reviews,
        }),
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "review_entries",
                "arguments": {"key": plain_draft.key, "entries": [plain_draft.input]}
            }
        }),
    )
    .await
    else {
        return Err("review_entries returned no reply".into());
    };
    ensure(
        reply["result"]["isError"] == false,
        "company.set review draft failed to open",
    )?;
    let card = &reply["result"]["structuredContent"];
    let enum_keys = card["operation"]["input"]["properties"]["key"]["enum"]
        .as_array()
        .ok_or("missing company.set enum keys")?;
    ensure(
        enum_keys == &[json!(ALPHA_ENDPOINT)],
        "company.set review enum must expose only non-secret permitted keys",
    )?;
    let mut probe = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            include_str!("tenant-settings-review-probe.mjs"),
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    probe
        .stdin
        .take()
        .ok_or("missing review probe stdin")?
        .write_all(&serde_json::to_vec(&json!({
            "card": card,
            "html": registry.apps["review_entries"].definition.html,
            "plain": ALPHA_ENDPOINT,
            "secret": ALPHA_SECRET,
            "value": SUBMITTED_SECRET
        }))?)?;
    ensure(
        probe.wait()?.success(),
        "review card probe failed for company.set",
    )?;

    // Valid plain company.set + company.restore through Plans (with agent scope audit).
    let set_ops = [company_set(
        Some(100),
        ALPHA_ENDPOINT,
        "https://agent-einvoice.example.invalid",
    )];
    let preview = plans.preview(db, &delegated_browser, &set_ops).await?;
    ensure(
        preview["valid"] == true,
        "company.set preview for ALPHA_ENDPOINT must succeed",
    )?;
    plans
        .commit(db, &delegated, &delegated_browser, &set_ops)
        .await?;
    let after_agent_set = registry
        .read(
            db,
            &delegated,
            "base.settings_editor.company.list",
            &json!({"company_id": 100, "module": ALPHA_MODULE}),
        )
        .await?;
    let endpoint_json = after_agent_set["result"]["settings"]
        .as_array()
        .and_then(|s| s.iter().find(|item| item["key"] == ALPHA_ENDPOINT))
        .ok_or("missing ALPHA_ENDPOINT after agent set")?;
    ensure(
        endpoint_json["value"] == "https://agent-einvoice.example.invalid"
            && endpoint_json["set_for_company"] == true,
        "company.set commit did not update Company 100 override",
    )?;

    // Refusals over agent contracts: global settings, non-delegated, other module, withheld field, sibling company, cross-tenant company.
    for bad_key in [
        GLOBAL_SETTING,
        OPERATOR_COMPANY_ONLY,
        BETA_SETTING,
        ALPHA_RESTRICTED,
    ] {
        let bad_preview = plans
            .preview(
                db,
                &delegated_browser,
                &[company_set(Some(100), bad_key, "nope")],
            )
            .await?;
        ensure(
            bad_preview["valid"] == false,
            &format!("company.set must refuse unauthorized key {bad_key}"),
        )?;
    }
    for bad_company in [101_i64, 1_i64] {
        ensure(
            registry
                .read(
                    db,
                    &delegated,
                    "base.settings_editor.company.list",
                    &json!({"company_id": bad_company}),
                )
                .await
                .is_err(),
            &format!("company.list must refuse unauthorized company {bad_company}"),
        )?;
        let bad_write = plans
            .preview(
                db,
                &delegated_browser,
                &[company_set(Some(bad_company), ALPHA_ENDPOINT, "nope")],
            )
            .await?;
        ensure(
            bad_write["valid"] == false,
            &format!("company.set must refuse unauthorized company {bad_company}"),
        )?;
    }

    // Archived Company 102: readable via company.list (company_archived=true), refused on company.set/restore.
    let archived_list = registry
        .read(
            db,
            &delegated,
            "base.settings_editor.company.list",
            &json!({"company_id": 102}),
        )
        .await?;
    ensure(
        archived_list["result"]["company_archived"] == true,
        "archived company where admin kept a desk must report company_archived=true on list",
    )?;
    let archived_set = plans
        .preview(
            db,
            &delegated_browser,
            &[company_set(
                Some(102),
                ALPHA_ENDPOINT,
                "https://blocked.example.invalid",
            )],
        )
        .await?;
    ensure(
        archived_set["valid"] == false
            && archived_set.to_string().contains("archived and read-only"),
        "company.set on archived company must refuse with archived message",
    )?;

    // Restore plain setting on Company 100.
    let restore_ops = [company_restore(Some(100), ALPHA_ENDPOINT)];
    ensure(
        plans.preview(db, &delegated_browser, &restore_ops).await?["valid"] == true,
        "company.restore preview must succeed",
    )?;
    plans
        .commit(db, &delegated, &delegated_browser, &restore_ops)
        .await?;
    println!(
        "ok  agent contracts list, set, restore and review-card probe passed with all refusals"
    );

    // 7. Immediate revocation proof:
    //    (a) Remove desks (100 and 102) while capability grant remains -> immediate refusal on page, LiveState, and agent contracts.
    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM user_desks WHERE tenant_id=2 AND person_id=50",
                &[],
            )
            .await?;
    }
    let (after_desk_drop, _) = http_get(
        &addr,
        "/system/settings?company=100",
        &delegated_login.token,
    )
    .await?;
    ensure(
        after_desk_drop == 403,
        "desk revocation must immediately block /system/settings with HTTP 403",
    )?;
    ensure(
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Refresh,
        })
        .await
        .is_err(),
        "desk revocation must immediately refuse open LiveState updates",
    )?;
    ensure(
        registry
            .read(
                db,
                &delegated,
                "base.settings_editor.company.list",
                &json!({"company_id": 100}),
            )
            .await
            .is_err(),
        "desk revocation must immediately block company.list",
    )?;
    ensure(
        plans
            .commit(db, &delegated, &delegated_browser, &set_ops)
            .await
            .is_err(),
        "desk revocation must immediately block company.set commit",
    )?;

    //    (b) Restore desk in Company 100, confirm access returns, then revoke ALPHA_MANAGE capability -> immediate refusal.
    {
        let client = db.get().await?;
        client
            .execute(
                "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(2,50,100)",
                &[],
            )
            .await?;
    }
    let (restored_desk_status, _) = http_get(
        &addr,
        "/system/settings?company=100",
        &delegated_login.token,
    )
    .await?;
    ensure(
        restored_desk_status == 200,
        "restoring desk must restore /system/settings access",
    )?;

    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM principal_roles WHERE tenant_id=2 AND user_id=5 AND role_id=$1",
                &[&alpha_role_id],
            )
            .await?;
    }
    let (after_cap_revoke, _) = http_get(
        &addr,
        "/system/settings?company=100",
        &delegated_login.token,
    )
    .await?;
    ensure(
        after_cap_revoke == 403,
        "capability revocation must immediately block /system/settings with HTTP 403",
    )?;
    ensure(
        live.update(LiveRequest {
            db,
            scope: &delegated,
            credential: &delegated_login.token,
            input: LiveInput::Event(&json!({
                "type": "save_settings",
                format!("settings[{ALPHA_ENDPOINT}]"): "https://after-revoke.example.invalid"
            })),
        })
        .await
        .is_err(),
        "capability revocation must immediately refuse open LiveState save_settings",
    )?;
    ensure(
        registry
            .read(
                db,
                &delegated,
                "base.settings_editor.company.list",
                &json!({"company_id": 100}),
            )
            .await
            .is_err(),
        "capability revocation must immediately block company.list",
    )?;
    ensure(
        plans
            .commit(db, &delegated, &delegated_browser, &set_ops)
            .await
            .is_err(),
        "capability revocation must immediately block company.set commit",
    )?;
    println!(
        "ok  desk revocation and capability revocation immediately block all reads and writes"
    );
    println!("walkthrough complete; no secret value was printed");
    Ok(())
}
