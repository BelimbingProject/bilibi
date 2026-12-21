//! Disposable-database walkthrough for `base/settings_editor` operator
//! contracts (`setting.list`, `setting.set`, `setting.clear`,
//! `settings.restore`, `image.set`, `image.remove`), browser `PageContracts`,
//! and human-only `save_secret_setting`. Never prints credentials or secrets.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_base::{authz::grants::Grants, media::Media, step_up::StepUp};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];

struct AgentAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(
                    tx,
                    &self.claims,
                    true,
                    "operator-settings-walkthrough",
                    None,
                )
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

struct Connector<'a> {
    scope: &'a Scope,
    authority: &'a dyn PlanAuthority,
    registry: &'a Registry,
    plans: &'a Plans,
    step_up: &'a StepUp,
    reviews: &'a Reviews,
}
impl Connector<'_> {
    async fn raw_call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let result = mcp::dispatch(
            db,
            self.registry,
            self.plans,
            Some(Session {
                scope: self.scope,
                authority: self.authority,
                step_up: self.step_up,
                reviews: self.reviews,
                chat: None,
            }),
            &message,
        )
        .await;
        let Outcome::Reply(reply) = result else {
            return Err(format!("{name} did not return an MCP reply").into());
        };
        Ok(reply)
    }
    async fn call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let reply = self.raw_call(db, name, arguments).await?;
        if reply["result"]["isError"] != false {
            return Err(format!("{name} refused: {}", reply["result"]["structuredContent"]).into());
        }
        Ok(reply["result"]["structuredContent"].clone())
    }
    async fn read(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let answer = self
            .call(db, "read", json!({ "key": key, "input": input }))
            .await?;
        Ok(answer["result"].clone())
    }
    async fn plan(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "plan", json!({ "operations": operations }))
            .await
    }
    async fn commit(&self, db: &mut Db, operations: &Value) -> Result<Value> {
        self.call(db, "commit", json!({ "operations": operations }))
            .await
    }
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let ops = json!([{ "key": key, "input": input }]);
        let preview = self.plan(db, &ops).await?;
        if preview["valid"] != true {
            return Err(format!("{key} preview refused: {}", preview["results"]).into());
        }
        self.commit(db, &ops).await
    }
}

async fn connect_agent(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
    name: &str,
) -> Result<(Scope, String, Arc<AgentAccess>, AgentClaims)> {
    let login = app
        .user
        .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let browser = app.security.guard(db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access.start_device(db, CLIENT_ID, name).await?;
    access
        .decide(db, &browser, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
    let claims = access.authenticate(db, &tokens.access_token, None).await?;
    let scope = access.seal(db, &claims, name, None).await?;
    Ok((scope, login.token, access, claims))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_OPERATOR_SETTINGS_DEMO").as_deref() != Ok("yes")
        || std::env::var("BILIBI_SETTINGS_KEY").is_err()
    {
        return Err(
            "set BILIBI_DISPOSABLE_OPERATOR_SETTINGS_DEMO=yes, BILIBI_SETTINGS_KEY, and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_web::modules()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:35584")?;
    bilibi_database::seeds::run(db, &modules, app.services.catalog()?, &app.services).await?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;

    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let step_up = app.services.get::<StepUp>(bilibi_base::step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;
    let media = app.services.get::<Media>(bilibi_base::media::SERVICE)?;

    let (ai_scope, ai_token, ai_access, ai_claims) =
        connect_agent(db, &app, "ai@agent.my", "Operator settings walkthrough").await?;
    let ai_browser = app.security.guard(db, &ai_token).await?;
    let ai_auth = AgentAuthority {
        access: &ai_access,
        claims: ai_claims,
    };
    let ai = Connector {
        scope: &ai_scope,
        authority: &ai_auth,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    println!("== 1. setting.list across scopes (secrets masked)");
    let global_list = ai
        .read(db, bilibi_settings_editor::SETTING_LIST, json!({}))
        .await?;
    let settings = global_list["settings"]
        .as_array()
        .ok_or("settings list missing")?;
    let secret = settings
        .iter()
        .find(|item| {
            item["encrypted"] == true
                && item["value_type"] == "string"
                && item["step_up_operation"].is_null()
        })
        .or_else(|| {
            settings
                .iter()
                .find(|item| item["encrypted"] == true && item["step_up_operation"].is_null())
        })
        .or_else(|| settings.iter().find(|item| item["encrypted"] == true))
        .ok_or("expected an encrypted setting in global list")?;
    assert_eq!(secret["value"], Value::Null);
    assert_eq!(secret["write_via"], "browser_only");
    let secret_key = secret["key"].as_str().ok_or("secret key")?.to_owned();
    let secret_type = secret["value_type"].as_str().unwrap_or("string").to_owned();

    let tenant_list = ai
        .read(
            db,
            bilibi_settings_editor::SETTING_LIST,
            json!({ "scope": "tenant" }),
        )
        .await?;
    assert_eq!(tenant_list["scope"], "tenant");
    let company_list = ai
        .read(
            db,
            bilibi_settings_editor::SETTING_LIST,
            json!({ "scope": "company", "company_id": 1 }),
        )
        .await?;
    assert_eq!(company_list["scope"], "company");

    println!("== 2. setting.set (non-secret ok, secret refused)");
    let secret_refused = ai
        .plan(
            db,
            &json!([{
                "key": bilibi_settings_editor::SETTING_SET,
                "input": { "key": secret_key, "value": "disposable-walkthrough-placeholder" }
            }]),
        )
        .await?;
    assert_eq!(secret_refused["valid"], false);
    assert_eq!(
        secret_refused["operations"][0]["input"],
        json!({ "key": secret_key })
    );
    assert!(
        !secret_refused
            .to_string()
            .contains("disposable-walkthrough-placeholder"),
        "refused encrypted setting.set plan must not echo secret value"
    );

    let rpm_set = ai
        .write(
            db,
            bilibi_settings_editor::SETTING_SET,
            json!({
                "key": "agent_api.mcp_requests_per_minute",
                "value": "45"
            }),
        )
        .await?;
    assert_eq!(rpm_set["results"][0]["result"]["result"]["step"], "saved");

    println!("== 3. setting.clear and settings.restore");
    let cleared = ai
        .write(
            db,
            bilibi_settings_editor::SETTING_CLEAR,
            json!({ "key": "agent_api.mcp_requests_per_minute" }),
        )
        .await?;
    assert_eq!(cleared["results"][0]["result"]["result"]["changed"], true);

    ai.write(
        db,
        bilibi_settings_editor::SETTING_SET,
        json!({ "key": "agent_api.mcp_requests_per_minute", "value": "55" }),
    )
    .await?;
    let restored = ai
        .write(
            db,
            bilibi_settings_editor::SETTINGS_RESTORE,
            json!({ "keys": ["agent_api.mcp_requests_per_minute"] }),
        )
        .await?;
    assert_eq!(restored["results"][0]["result"]["result"]["restored"], 1);

    println!("== 4. image.set & image.remove (branding.logo panel)");
    let asset = media
        .put_public_raster_image(
            db,
            &ai_scope,
            "branding",
            bilibi_base::media::Upload {
                filename: "logo.png".into(),
                bytes: TINY_PNG.to_vec(),
            },
            1024 * 1024,
        )
        .await?;
    db.release();
    let img_set = ai
        .write(
            db,
            bilibi_settings_editor::IMAGE_SET,
            json!({ "key": "branding.logo", "asset_id": asset.id }),
        )
        .await?;
    assert_eq!(
        img_set["results"][0]["result"]["result"]["asset_id"],
        asset.id
    );
    let img_remove = ai
        .write(
            db,
            bilibi_settings_editor::IMAGE_REMOVE,
            json!({ "key": "branding.logo" }),
        )
        .await?;
    assert_eq!(
        img_remove["results"][0]["result"]["result"]["removed"],
        true
    );

    println!("== 5. Browser PageContracts save_settings + human-only save_secret_setting");
    let pages = app
        .services
        .get::<PageService<Scope, Error>>("base/settings_editor.pages")?;
    let empty = HashMap::new();
    let mut state = pages
        .0
        .mount(PageRequest {
            db,
            operation: "global",
            scope: Some(&ai_browser),
            path: &empty,
            query: &empty,
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("settings page did not mount")?;
    state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({
                "type": "edit_setting",
                "key": "agent_api.mcp_requests_per_minute"
            })),
            db,
        })
        .await?;
    let saved_body = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({
                "type": "save_settings",
                "settings[agent_api.mcp_requests_per_minute]": "65"
            })),
            db,
        })
        .await?;
    assert!(saved_body.html.contains("1 setting updated."));

    state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({
                "type": "edit_setting",
                "key": secret_key
            })),
            db,
        })
        .await?;
    let secret_form = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Refresh,
            db,
        })
        .await?;
    assert!(secret_form.html.contains("save_secret_setting"));
    let secret_marker = "walkthrough-secret-entry";
    let secret_payload = if secret_type == "array_or_object" {
        json!({ "walkthrough": secret_marker }).to_string()
    } else {
        secret_marker.to_owned()
    };
    let secret_saved = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({
                "type": "save_secret_setting",
                format!("settings[{secret_key}]"): secret_payload
            })),
            db,
        })
        .await?;
    assert!(
        secret_saved.html.contains("1 setting updated."),
        "expected secret save confirmation for {secret_key} (notice={:?})",
        secret_saved.notice
    );

    // Setting clear via MCP clears the encrypted override without reading or passing plaintext.
    ai.write(
        db,
        bilibi_settings_editor::SETTING_CLEAR,
        json!({ "key": secret_key }),
    )
    .await?;
    ai.write(
        db,
        bilibi_settings_editor::SETTING_CLEAR,
        json!({ "key": "agent_api.mcp_requests_per_minute" }),
    )
    .await?;

    let leaked_audit: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE to_jsonb(base_audit_mutations)::text LIKE '%' || $1 || '%'",
            &[&secret_marker],
        )
        .await?
        .get(0);
    assert_eq!(leaked_audit, 0, "plaintext secret leaked into audit trail");

    println!("== 6. Preserve install-seeded global settings on Restore Defaults and Clear");
    let settings_store = app
        .services
        .get::<bilibi_base::settings::Settings>("base/settings.store")?;
    let seeded_disks = settings_store
        .get_global(&**db.get().await?, "media.disks")
        .await?;
    let seeded_artifacts = settings_store
        .get_global(&**db.get().await?, "artifacts.storage_root")
        .await?;
    let seeded_role = settings_store
        .get_global(&**db.get().await?, "instance.role")
        .await?;
    assert!(
        seeded_disks.as_object().is_some_and(|m| !m.is_empty()),
        "expected seeded media.disks, got {seeded_disks}"
    );
    assert!(
        seeded_artifacts.as_str().is_some_and(|s| !s.is_empty()),
        "expected seeded artifacts.storage_root, got {seeded_artifacts}"
    );
    assert_eq!(seeded_role, json!("development"));

    let listed_after_seed = ai
        .read(db, bilibi_settings_editor::SETTING_LIST, json!({}))
        .await?;
    let listed_items = listed_after_seed["settings"]
        .as_array()
        .ok_or("settings list missing")?;
    let media_disks_item = listed_items
        .iter()
        .find(|item| item["key"] == "media.disks")
        .ok_or("media.disks missing from setting.list")?;
    let artifacts_root_item = listed_items
        .iter()
        .find(|item| item["key"] == "artifacts.storage_root")
        .ok_or("artifacts.storage_root missing from setting.list")?;
    let rpm_item = listed_items
        .iter()
        .find(|item| item["key"] == "agent_api.mcp_requests_per_minute")
        .ok_or("agent_api.mcp_requests_per_minute missing from setting.list")?;
    assert_eq!(media_disks_item["install_seeded"], true);
    assert_eq!(artifacts_root_item["install_seeded"], true);
    assert_eq!(rpm_item["install_seeded"], false);

    // Filter to install-seeded rows and verify "Set by installation" hint.
    let seeded_view = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Params(&HashMap::from([(
                "keys".into(),
                "media.disks,artifacts.storage_root".into(),
            )])),
            db,
        })
        .await?;
    assert!(
        seeded_view.html.contains("Set by installation"),
        "expected 'Set by installation' hint on install-seeded global rows"
    );

    // Fresh seeded global scope: browser request_restore shows info flash, no dialog.
    let fresh_restore = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "request_restore" })),
            db,
        })
        .await?;
    assert!(
        !fresh_restore.html.contains("restore-defaults-confirm"),
        "fresh seeded global scope must not open confirm dialog"
    );
    assert_eq!(
        fresh_restore.notice,
        Some((
            bilibi_ui::StatusKind::Info,
            "Nothing to restore because installation settings are kept.".into()
        ))
    );

    // MCP settings.restore with omitted keys returns restored=0 and lists both in preserved.
    let mcp_fresh_restore = ai
        .write(db, bilibi_settings_editor::SETTINGS_RESTORE, json!({}))
        .await?;
    let mcp_fresh_result = &mcp_fresh_restore["results"][0]["result"]["result"];
    assert_eq!(mcp_fresh_result["restored"], 0);
    assert_eq!(mcp_fresh_result["keys"], json!([]));
    assert_eq!(
        mcp_fresh_result["preserved"],
        json!(["artifacts.storage_root", "media.disks"])
    );

    // Add 1 manual global override, then verify browser confirm dialog & restore.
    ai.write(
        db,
        bilibi_settings_editor::SETTING_SET,
        json!({ "key": "agent_api.mcp_requests_per_minute", "value": "77" }),
    )
    .await?;
    let confirm_body = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "request_restore" })),
            db,
        })
        .await?;
    assert!(
        confirm_body.html.contains("restore-defaults-confirm"),
        "expected restore confirm dialog with 1 manual override"
    );
    assert!(
        confirm_body.html.contains("1 changed setting"),
        "confirm dialog must count only the 1 manual override"
    );
    assert!(
        confirm_body
            .html
            .contains("Changed settings return to defaults while installation settings are kept."),
        "confirm dialog must state installation settings are kept"
    );
    let restored_body = state
        .update(LiveRequest {
            scope: &ai_browser,
            credential: &ai_token,
            input: LiveInput::Event(&json!({ "type": "restore_defaults" })),
            db,
        })
        .await?;
    assert_eq!(
        restored_body.notice,
        Some((
            bilibi_ui::StatusKind::Success,
            "1 override cleared, while installation settings are kept.".into()
        ))
    );
    assert_eq!(
        settings_store
            .get_global(&**db.get().await?, "media.disks")
            .await?,
        seeded_disks
    );
    assert_eq!(
        settings_store
            .get_global(&**db.get().await?, "artifacts.storage_root")
            .await?,
        seeded_artifacts
    );
    assert_eq!(
        settings_store
            .get_global(&**db.get().await?, "instance.role")
            .await?,
        seeded_role
    );

    // Explicit MCP settings.restore naming install-seeded keys keeps both.
    let explicit_restore = ai
        .write(
            db,
            bilibi_settings_editor::SETTINGS_RESTORE,
            json!({ "keys": ["media.disks", "artifacts.storage_root"] }),
        )
        .await?;
    let explicit_result = &explicit_restore["results"][0]["result"]["result"];
    assert_eq!(explicit_result["restored"], 0);
    assert_eq!(explicit_result["keys"], json!([]));
    assert_eq!(
        explicit_result["preserved"],
        json!(["artifacts.storage_root", "media.disks"])
    );

    // Explicit MCP setting.clear and empty-string setting.set refuse on install-seeded keys.
    let clear_refused = ai
        .plan(
            db,
            &json!([{
                "key": bilibi_settings_editor::SETTING_CLEAR,
                "input": { "key": "media.disks" }
            }]),
        )
        .await?;
    assert_eq!(clear_refused["valid"], false);
    let empty_set_refused = ai
        .plan(
            db,
            &json!([{
                "key": bilibi_settings_editor::SETTING_SET,
                "input": { "key": "artifacts.storage_root", "value": "" }
            }]),
        )
        .await?;
    assert_eq!(empty_set_refused["valid"], false);

    // Live post-restore upload proof: raster upload succeeds and artifacts root still resolves.
    let post_restore_asset = media
        .put_public_raster_image(
            db,
            &ai_scope,
            "branding",
            bilibi_base::media::Upload {
                filename: "post-restore-logo.png".into(),
                bytes: TINY_PNG.to_vec(),
            },
            1024 * 1024,
        )
        .await?;
    assert!(
        post_restore_asset.id > 0,
        "post-restore media upload must succeed"
    );
    assert_eq!(
        settings_store
            .get_global(&**db.get().await?, "artifacts.storage_root")
            .await?,
        seeded_artifacts
    );

    println!("operator-settings-walkthrough ok");
    Ok(())
}
