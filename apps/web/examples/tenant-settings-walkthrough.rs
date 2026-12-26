//! Real tenant-setting operation walkthrough on a disposable migrated database.
//! It proves explicit delegation, source reporting, reviewed set/restore,
//! secret redaction, mutation audit and isolation from a second tenant.
use bilibi_agent::{AgentAccess, Decision, CLIENT_ID};
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry, Reviews,
};
use bilibi_authz::{grants::Grants, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_base::settings::{
    Definition, Editor, ScopeKind, Setting, TenantAdmin, ValueType, DEFINITIONS, TENANT_ADMIN,
};
use bilibi_base::settings_editor::{TENANT_MANAGE, TENANT_VIEW};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_module_registry::{Contribution, Layer, Module, Provenance};
use bilibi_tenancy::ProofFuture;
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
};
use tokio_postgres::Transaction;

#[path = "support/agent_authority.rs"]
mod agent_authority;
use agent_authority::AgentAuthority;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const PLAIN: &str = "walkthrough.tenant_settings.plain";
const SECRET: &str = "walkthrough.tenant_settings.secret";
const SECRET_TEXT: &str = "walkthrough-secret-must-not-appear";
const SUBMITTED_SECRET: &str = "submitted-secret-must-not-appear";

macro_rules! provenance {
    () => {
        Provenance {
            module: "extensions/tenant_settings_reference",
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Module { id: "extensions/tenant_settings_reference", layer: Layer::Extensions,
        dependencies: &["base/authz", "base/settings", "base/settings_editor"], migrations: &[], services: &[] }
}
inventory::submit! { Contribution::new(VOCABULARY, "tenant_settings_reference.roles", provenance!(), &VocabularyContribution {
    domains: &[], verbs: &[], capabilities: &[],
    roles: &[RoleDefinition { code: "manager", name: "manager", description: "Extension of the fixture manager role", grant_all: false, capabilities: &[TENANT_VIEW, TENANT_MANAGE] }],
    system_principals: &[],
}) }
inventory::submit! { Contribution::new(DEFINITIONS, PLAIN, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!("inherited"),
    nullable: false, encrypted: false, minimum: None, maximum: None, validator: None,
    editor: Some(Editor { group: "Walkthrough", label: "Plain tenant setting", help: "A walkthrough value delegated to tenant administrators.", capability: None, reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(TENANT_ADMIN, PLAIN, provenance!(), &TenantAdmin) }
inventory::submit! { Contribution::new(DEFINITIONS, SECRET, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::Tenant], default: || json!(SECRET_TEXT),
    nullable: false, encrypted: true, minimum: None, maximum: None, validator: None,
    editor: Some(Editor { group: "Walkthrough", label: "Secret tenant setting", help: "A walkthrough secret that must remain masked.", capability: None, reveal_duration_ms: 5_000 }),
})) }
inventory::submit! { Contribution::new(TENANT_ADMIN, SECRET, provenance!(), &TenantAdmin) }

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

fn setting(key: &str, value: &str) -> PlannedOperation {
    PlannedOperation {
        key: "base.settings_editor.tenant.set".into(),
        input: json!({"key":key,"value":value}),
    }
}

fn restore(key: &str) -> PlannedOperation {
    PlannedOperation {
        key: "base.settings_editor.tenant.restore".into(),
        input: json!({"key":key}),
    }
}

async fn list(
    db: &mut Db,
    registry: &Registry,
    scope: &bilibi_tenancy::Scope,
) -> Result<Value, Box<dyn std::error::Error>> {
    Ok(registry
        .read(db, scope, "base.settings_editor.tenant.list", &json!({}))
        .await?)
}

fn prove_masked(value: &Value) -> Result<(), Box<dyn std::error::Error>> {
    let text = value.to_string();
    if text.contains(SECRET_TEXT) {
        return Err("tenant setting list revealed a secret".into());
    }
    let secret = value["result"]["settings"]
        .as_array()
        .and_then(|settings| settings.iter().find(|setting| setting["key"] == SECRET))
        .ok_or("delegated secret missing from list")?;
    if secret.get("value") != Some(&Value::Null)
        || secret["secret"] != true
        || secret["secret_is_set"] != true
    {
        return Err("delegated secret was not masked".into());
    }
    Ok(())
}

fn prove_secret_refusal(
    response: &Value,
    fields: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let text = response.to_string();
    if text.contains(SUBMITTED_SECRET)
        || text.contains(SECRET_TEXT)
        || !fields["key"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message
                    .as_str()
                    .is_some_and(|message| message.contains("/system/settings"))
            })
        })
    {
        return Err(
            "encrypted Set must refuse the value and direct the person to System Settings".into(),
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_TENANT_SETTINGS_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_TENANT_SETTINGS_DEMO=disposable and DATABASE_URL to a disposable migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35579")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let admin_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let other_login = app
        .user
        .login(
            db,
            "manager@other.example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;
    let other = app.security.guard(db, &other_login.token).await?;
    let admin_browser = Browser {
        app: &app,
        token: &admin_login.token,
    };
    let before = list(db, &registry, &admin).await?;
    prove_masked(&before)?;
    // Customisation discovery lists the same delegated settings and keeps the secret unread.
    let discovered = registry
        .read(
            db,
            &admin,
            "base.labels.customisations.discover",
            &json!({"purpose":"tenant configuration","page_size":100}),
        )
        .await?;
    let found = |key: &str| {
        discovered["result"]["choices"]
            .as_array()
            .and_then(|choices| choices.iter().find(|choice| choice["subject"] == key))
            .cloned()
    };
    let (plain, secret) = (
        found(PLAIN).ok_or("plain setting not discovered")?,
        found(SECRET).ok_or("secret setting not discovered")?,
    );
    if discovered.to_string().contains(SECRET_TEXT)
        || secret["value"] != json!({"restricted":true})
        || plain["value"] != "inherited"
        || plain["source"] != "default"
        || plain["limits"]["type"] != "string"
        || plain["available_writes"]
            != json!([
                "base.settings_editor.tenant.set",
                "base.settings_editor.tenant.restore"
            ])
        || secret["available_writes"] != json!(["base.settings_editor.tenant.restore"])
        || discovered["result"]["sections"][0]["operations"]["restore"]["key"]
            != "base.settings_editor.tenant.restore"
    {
        return Err("customisation discovery misreported tenant settings".into());
    }
    println!("tenant 1 before: {before}");

    let secret_operations = [setting(SECRET, SUBMITTED_SECRET)];
    let secret_preview = plans
        .preview(db, &admin_browser, &secret_operations)
        .await?;
    if secret_preview["valid"] != false
        || secret_preview["operations"][0]["input"] != json!({"key": SECRET})
    {
        return Err(
            "dry run must refuse an encrypted Set while preserving key and omitting secret value"
                .into(),
        );
    }
    prove_secret_refusal(
        &secret_preview,
        &secret_preview["results"][0]["error"]["fields"],
    )?;
    match plans
        .commit(db, &admin, &admin_browser, &secret_operations)
        .await
    {
        Err(bilibi_agent_api::Error::PlanRejected(results)) => {
            prove_secret_refusal(&results, &results[0]["error"]["fields"])?;
        }
        _ => return Err("commit did not refuse the encrypted Set during validation".into()),
    }
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let step_up = app
        .services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(db, CLIENT_ID, "Tenant settings walkthrough")
        .await?;
    access
        .decide(db, &admin, &device.user_code, Decision::Approve)
        .await?;
    let connection = access
        .list_connections(db, &admin)
        .await?
        .into_iter()
        .next()
        .ok_or("device approval did not create a connection")?;
    let claims = access
        .review_claims(db, &admin, connection.id, admin.tenant(), admin.user())
        .await?;
    let agent_authority = AgentAuthority {
        access: &access,
        claims: &claims,
        trace: "tenant-settings-walkthrough",
    };
    let agent = access
        .seal(db, &claims, agent_authority.trace, None)
        .await?;
    let plain_draft = setting(PLAIN, "tenant-one");
    let message = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"review_entries","arguments":{"key":plain_draft.key,"entries":[plain_draft.input]}
    }});
    let Outcome::Reply(reply) = mcp::dispatch(
        db,
        &registry,
        &plans,
        Some(Session {
            scope: &agent,
            authority: &agent_authority,
            step_up: &step_up,
            reviews: &reviews,
            chat: None,
        }),
        &message,
    )
    .await
    else {
        return Err("plain settings draft did not return a tool reply".into());
    };
    if reply["result"]["isError"] != false {
        return Err("plain settings draft did not open".into());
    }
    let card = &reply["result"]["structuredContent"];
    let keys = card["operation"]["input"]["properties"]["key"]["enum"]
        .as_array()
        .ok_or("review did not provide verified Set choices")?;
    if !keys.iter().any(|key| key == PLAIN) || keys.iter().any(|key| key == SECRET) {
        return Err(
            "Set choices must include the plain fixture setting and exclude the encrypted one"
                .into(),
        );
    }
    let mut browser_probe = Command::new("node")
        .args([
            "--input-type=module",
            "-e",
            include_str!("tenant-settings-review-probe.mjs"),
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    browser_probe
        .stdin
        .take()
        .ok_or("missing review probe input")?
        .write_all(&serde_json::to_vec(&json!({
            "card":card, "html":registry.apps["review_entries"].definition.html,
            "plain":PLAIN, "secret":SECRET, "value":SUBMITTED_SECRET
        }))?)?;
    if !browser_probe.wait()?.success() {
        return Err("the review card admitted an encrypted settings edit".into());
    }
    let mut carried_value = restore(SECRET);
    carried_value.input["value"] = json!(SUBMITTED_SECRET);
    let mut unknown_set_field = setting(PLAIN, "tenant-one");
    unknown_set_field.input["extra"] = json!(SUBMITTED_SECRET);
    for (operation, error_field) in [
        (&secret_operations[0], "key"),
        (&carried_value, "input"),
        (&unknown_set_field, "input"),
    ] {
        for arguments in [
            json!({"key":operation.key,"entries":[operation.input]}),
            json!({"operations":[operation]}),
        ] {
            let message = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"review_entries","arguments":arguments}});
            let Outcome::Reply(reply) = mcp::dispatch(
                db,
                &registry,
                &plans,
                Some(Session {
                    scope: &agent,
                    authority: &agent_authority,
                    step_up: &step_up,
                    reviews: &reviews,
                    chat: None,
                }),
                &message,
            )
            .await
            else {
                return Err("review opener returned no tool reply".into());
            };
            if reply["result"]["isError"] != true {
                return Err("review opener accepted an unsafe settings draft".into());
            }
            let body = &reply["result"]["structuredContent"];
            if error_field == "key" {
                prove_secret_refusal(&reply, &body["fields"])?;
            } else if body["error"] != "invalid_input"
                || !body["fields"][error_field].is_array()
                || reply.to_string().contains(SUBMITTED_SECRET)
            {
                return Err(
                    "review opener must reject undeclared fields without reflecting their values"
                        .into(),
                );
            }
        }
    }
    println!("encrypted Set is refused without reflecting its value");

    let matching_default = [setting(PLAIN, "inherited")];
    let preview = plans.preview(db, &admin_browser, &matching_default).await?;
    let change = &preview["results"][0]["preview"]["result"];
    if preview["valid"] != true
        || preview["operations"][0]["input"]["value"] != "inherited"
        || change["source_before"] != "default"
        || change["source_after"] != "tenant"
        || change["will_change"] != true
    {
        return Err("setting the inherited value must preview a new override".into());
    }
    plans
        .commit(db, &admin, &admin_browser, &matching_default)
        .await?;
    {
        let listed = list(db, &registry, &admin).await?;
        let plain = listed["result"]["settings"]
            .as_array()
            .and_then(|settings| settings.iter().find(|setting| setting["key"] == PLAIN))
            .ok_or("delegated plain setting missing from list")?;
        if plain["value"] != "inherited"
            || plain["source"] != "tenant"
            || plain["set_for_tenant"] != true
        {
            return Err("setting the inherited value must persist a tenant override".into());
        }
    }

    let operations = [setting(PLAIN, "tenant-one")];
    let preview = plans.preview(db, &admin_browser, &operations).await?;
    println!("set review: {preview}");
    let set = plans
        .commit(db, &admin, &admin_browser, &operations)
        .await?;
    println!("set result: {set}");

    let tenant_one = { list(db, &registry, &admin).await? };
    let tenant_two = { list(db, &registry, &other).await? };
    prove_masked(&tenant_one)?;
    prove_masked(&tenant_two)?;
    if tenant_one["result"]["settings"] == tenant_two["result"]["settings"] {
        return Err("tenant setting override was not isolated".into());
    }
    println!("tenant 1 after set: {tenant_one}");
    println!("tenant 2 remains inherited: {tenant_two}");

    let operations = [restore(PLAIN)];
    let preview = plans.preview(db, &admin_browser, &operations).await?;
    println!("restore review: {preview}");
    let restored = plans
        .commit(db, &admin, &admin_browser, &operations)
        .await?;
    println!("restore result: {restored}");

    let client = db.get().await?;
    let row = client
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='base/settings'",
            &[&admin.tenant()],
        )
        .await?;
    let audit_count: i64 = row.get(0);
    if audit_count < 2 {
        return Err(Error::Internal.into());
    }
    println!("settings mutation audit rows for tenant 1: {audit_count}");
    println!("walkthrough complete; no secret value was printed");
    Ok(())
}
