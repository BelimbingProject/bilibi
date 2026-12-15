//! Disposable-database walkthrough for `base.media.image.upload` through AI
//! Connect (MCP plan and commit): an image stored for each destination is
//! accepted by that destination's save (`core.user.profile.update`,
//! `base.public.site.set`, `base.settings_editor.image.set`); a file of the
//! wrong type, one over the page's size limit and a caller who may not change
//! the image are refused before anything is stored. Never prints credentials.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews,
};
use bilibi_base::{authz::grants::Grants, step_up::StepUp};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::{os::unix::fs::PermissionsExt, sync::Arc};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const UPLOAD: &str = "base.media.image.upload";
const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];
const GIF: &[u8] = &[
    b'G', b'I', b'F', b'8', b'9', b'a', 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xff, 0xff, 0xff,
    0x00, 0x00, 0x00, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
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
                .prove(tx, &self.claims, true, "image-upload-walkthrough", None)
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
    async fn call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let message = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let session = Session {
            scope: self.scope,
            authority: self.authority,
            step_up: self.step_up,
            reviews: self.reviews,
            chat: None,
        };
        let Outcome::Reply(reply) =
            mcp::dispatch(db, self.registry, self.plans, Some(session), &message).await
        else {
            return Err(format!("{name} did not return an MCP reply").into());
        };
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
    async fn plan(&self, db: &mut Db, key: &str, input: &Value) -> Result<Value> {
        let operations = json!([{ "key": key, "input": input }]);
        self.call(db, "plan", json!({ "operations": operations }))
            .await
    }
    /// Plans, then commits, and answers the committed step's result.
    async fn write(&self, db: &mut Db, key: &str, input: Value) -> Result<Value> {
        let preview = self.plan(db, key, &input).await?;
        if preview["valid"] != true {
            return Err(format!("{key} preview refused: {}", preview["results"]).into());
        }
        let operations = json!([{ "key": key, "input": input }]);
        let done = self
            .call(db, "commit", json!({ "operations": operations }))
            .await?;
        Ok(done["results"][0]["result"]["result"].clone())
    }
    /// Plans an upload the walkthrough expects refused, and answers why.
    async fn refused(&self, db: &mut Db, input: &Value) -> Result<String> {
        let preview = self.plan(db, UPLOAD, input).await?;
        if preview["valid"] != false {
            return Err(format!("expected a refusal, got {preview}").into());
        }
        Ok(preview["results"].to_string())
    }
}

fn upload(name: &str, bytes: &[u8], target: Value) -> Value {
    use base64::Engine as _;
    json!({
        "file_name": name,
        "content": base64::engine::general_purpose::STANDARD.encode(bytes),
        "for": target,
    })
}

async fn connect(
    db: &mut Db,
    app: &bilibi_web::App,
    email: &str,
    name: &str,
) -> Result<(Scope, Arc<AgentAccess>, AgentClaims)> {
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
    Ok((scope, access, claims))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_MEDIA_DEMO").as_deref() != Ok("yes") {
        return Err("set BILIBI_DISPOSABLE_MEDIA_DEMO=yes, BILIBI_MEDIA_DEMO_ROOT and DATABASE_URL to a disposable seeded database".into());
    }
    let root = std::env::var("BILIBI_MEDIA_DEMO_ROOT")?;
    std::fs::create_dir_all(&root)?;
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    db.get()
        .await?
        .execute(
            "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('media.disks',0,'global',0,$1,false) ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
            &[&json!({ "local": root })],
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:35584")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let step_up = app.services.get::<StepUp>(bilibi_base::step_up::SERVICE)?;
    let reviews = app.services.get::<Reviews>("base/agent_api.reviews")?;

    let (scope, access, claims) = connect(db, &app, "ai@agent.my", "Image upload").await?;
    let authority = AgentAuthority {
        access: &access,
        claims,
    };
    let ai = Connector {
        scope: &scope,
        authority: &authority,
        registry: &registry,
        plans: &plans,
        step_up: &step_up,
        reviews: &reviews,
    };

    println!("== 1. profile_image: a PNG is stored and the profile save takes its id");
    let stored = ai
        .write(
            db,
            UPLOAD,
            upload("me.png", PNG, json!({ "kind": "profile_image" })),
        )
        .await?;
    let profile_asset = stored["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_eq!(stored["type"], "image/png");
    let profile = ai.read(db, "core.user.profile.read", json!({})).await?;
    ai.write(
        db,
        "core.user.profile.update",
        json!({ "version": profile["version"], "name": profile["name"], "email": profile["email"], "image_asset_id": profile_asset }),
    )
    .await?;
    let saved: Value = db
        .get()
        .await?
        .query_one(
            "SELECT value FROM base_settings WHERE key='ui.profile_image_asset_id' AND scope_type='user' AND scope_id=$1",
            &[&scope.user()],
        )
        .await?
        .get(0);
    assert_eq!(saved, json!(profile_asset));
    println!("profile picture saved as asset {profile_asset}");

    println!("== 2. refusals: wrong type, over the page's size, a GIF the profile page refuses");
    let text = ai
        .refused(
            db,
            &upload(
                "notes.png",
                b"plain text, not an image",
                json!({ "kind": "profile_image" }),
            ),
        )
        .await?;
    assert!(text.contains("must be a PNG, JPEG or WebP image"), "{text}");
    let mut large = PNG.to_vec();
    large.resize(bilibi_core::user::PROFILE_IMAGE_MAX_BYTES as usize + 1, 0);
    let over = ai
        .refused(
            db,
            &upload("big.png", &large, json!({ "kind": "profile_image" })),
        )
        .await?;
    assert!(over.contains("of at most 1048576 bytes"), "{over}");
    let gif = ai
        .refused(
            db,
            &upload("me.gif", GIF, json!({ "kind": "profile_image" })),
        )
        .await?;
    assert!(gif.contains("must be a PNG, JPEG or WebP image"), "{gif}");
    let unknown = ai
        .refused(db, &upload("x.png", PNG, json!({ "kind": "banner" })))
        .await?;
    assert!(unknown.contains("for.kind"), "{unknown}");
    let profile_save = ai
        .plan(
            db,
            "core.user.profile.update",
            &json!({ "version": profile["version"], "name": profile["name"], "email": profile["email"], "image_asset_id": i64::MAX }),
        )
        .await?;
    assert_eq!(profile_save["valid"], false, "{profile_save}");
    println!(
        "refused: text as PNG, 1 MiB + 1 byte, GIF for a profile, unknown kind, unknown asset"
    );

    println!("== 3. public_site_logo: a GIF is stored and the site save takes its id");
    let logo = ai
        .write(
            db,
            UPLOAD,
            upload("logo.gif", GIF, json!({ "kind": "public_site_logo" })),
        )
        .await?;
    let logo_asset = logo["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_eq!(logo["type"], "image/gif");
    let site = ai
        .write(
            db,
            "base.public.site.set",
            json!({ "address": "image-walkthrough", "title": "Image walkthrough", "logo_asset_id": logo_asset }),
        )
        .await?;
    assert!(site.to_string().contains(&logo_asset.to_string()), "{site}");
    println!("public site logo saved as asset {logo_asset}");

    println!("== 4. setting: branding.logo is stored and image.set takes its id");
    let brand = ai
        .write(
            db,
            UPLOAD,
            upload(
                "brand.png",
                PNG,
                json!({ "kind": "setting", "key": "branding.logo" }),
            ),
        )
        .await?;
    let brand_asset = brand["asset_id"].as_i64().ok_or("no asset_id")?;
    let set = ai
        .write(
            db,
            "base.settings_editor.image.set",
            json!({ "key": "branding.logo", "asset_id": brand_asset }),
        )
        .await?;
    assert_eq!(set["asset_id"], brand_asset);
    let brand_gif = ai
        .refused(
            db,
            &upload(
                "brand.gif",
                GIF,
                json!({ "kind": "setting", "key": "branding.logo" }),
            ),
        )
        .await?;
    assert!(
        brand_gif.contains("must be a PNG, JPEG or WebP image"),
        "{brand_gif}"
    );
    println!("branding.logo saved as asset {brand_asset}; a GIF refused");

    println!("== 5. a viewer may store their own picture, not the site's logo or brand");
    let (viewer_scope, viewer_access, viewer_claims) =
        connect(db, &app, "viewer@example.test", "Viewer images").await?;
    let viewer_authority = AgentAuthority {
        access: &viewer_access,
        claims: viewer_claims,
    };
    let viewer = Connector {
        scope: &viewer_scope,
        authority: &viewer_authority,
        ..ai
    };
    let own = viewer
        .plan(
            db,
            UPLOAD,
            &upload("me.png", PNG, json!({ "kind": "profile_image" })),
        )
        .await?;
    assert_eq!(own["valid"], true, "{own}");
    viewer
        .refused(
            db,
            &upload("logo.png", PNG, json!({ "kind": "public_site_logo" })),
        )
        .await?;
    viewer
        .refused(
            db,
            &upload(
                "brand.png",
                PNG,
                json!({ "kind": "setting", "key": "branding.logo" }),
            ),
        )
        .await?;
    println!("viewer: own picture ok; logo and brand refused");

    println!("image-upload-walkthrough ok");
    Ok(())
}
