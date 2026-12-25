//! Disposable-database walkthrough for `base.media.image.upload` through AI
//! Connect (MCP plan and commit): staged images stay private and unservable
//! until claimed by their destination's save (`core.user.profile.update`,
//! `base.public.site.set`, `base.settings_editor.image.set`), retry reuse and
//! request-key conflicts hold, cross-destination/cross-uploader/stale-save
//! refusals leave no permanent public file, expired stages clean up rows and
//! files, and per-uploader and per-tenant caps hold with opportunistic sweeps.
//! Never prints credentials.
use bilibi_agent_api::{
    mcp::{self, Outcome, Session},
    plans::{PlanAuthority, PlanIdentity, Plans},
    Registry, Reviews, INLINE_FILE_BYTES,
};
use bilibi_base::{
    authz::grants::Grants,
    media::{
        Error as MediaError, Media, Signer, Upload, MAX_STAGED_PER_TENANT, MAX_STAGED_PER_UPLOADER,
        SERVICE as MEDIA_SERVICE,
    },
    step_up::StepUp,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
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
    async fn call_raw(&self, db: &mut Db, name: &str, arguments: Value) -> Result<(bool, Value)> {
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
        Ok((
            reply["result"]["isError"] == false,
            reply["result"]["structuredContent"].clone(),
        ))
    }
    async fn call(&self, db: &mut Db, name: &str, arguments: Value) -> Result<Value> {
        let (ok, body) = self.call_raw(db, name, arguments).await?;
        if !ok {
            return Err(format!("{name} refused: {body}").into());
        }
        Ok(body)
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
            .call(
                db,
                "commit",
                json!({ "operations": operations, "request_key":preview["request_key"] }),
            )
            .await?;
        Ok(done["results"][0]["result"]["result"].clone())
    }
    /// Sends a commit expected to fail and returns its error body.
    async fn commit_refused(&self, db: &mut Db, key: &str, input: &Value) -> Result<String> {
        let operations = json!([{ "key": key, "input": input }]);
        let preview = self.plan(db, key, input).await?;
        let (ok, body) = self
            .call_raw(
                db,
                "commit",
                json!({ "operations": operations, "request_key":preview["request_key"] }),
            )
            .await?;
        if ok {
            return Err(format!("expected {key} commit refusal, got {body}").into());
        }
        Ok(body.to_string())
    }
    /// Plans an upload expected refused, and answers why.
    async fn refused(&self, db: &mut Db, input: &Value) -> Result<String> {
        let preview = self.plan(db, UPLOAD, input).await?;
        if preview["valid"] != false {
            return Err(format!("expected a refusal, got {preview}").into());
        }
        Ok(preview["results"].to_string())
    }
}

fn upload(name: &str, bytes: &[u8], target: Value) -> Value {
    upload_with_key(name, bytes, target, None)
}

fn upload_with_key(name: &str, bytes: &[u8], target: Value, request_key: Option<&str>) -> Value {
    use base64::Engine as _;
    let mut payload = json!({
        "file_name": name,
        "content": base64::engine::general_purpose::STANDARD.encode(bytes),
        "for": target,
    });
    if let Some(key) = request_key {
        payload["request_key"] = json!(key);
    }
    payload
}

fn distinct_png(tag: u32) -> Vec<u8> {
    let mut bytes = PNG.to_vec();
    bytes.extend_from_slice(&tag.to_be_bytes());
    bytes
}

fn sized_png(tag: u32, total_bytes: usize) -> Vec<u8> {
    let mut bytes = distinct_png(tag);
    bytes.resize(total_bytes, (tag & 0xff) as u8);
    bytes
}

fn count_files(root: &Path) -> Result<i64> {
    let mut count = 0_i64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let stat = std::fs::symlink_metadata(entry.path())?;
            if stat.is_dir() {
                stack.push(entry.path());
            } else if stat.is_file() {
                count += 1;
            }
        }
    }
    Ok(count)
}

async fn assert_counts(
    db: &Db,
    root: &str,
    expected_assets: i64,
    expected_staged: i64,
    expected_files: i64,
    label: &str,
) -> Result<()> {
    let client = db.get().await?;
    let assets: i64 = client
        .query_one("SELECT count(*) FROM base_media_assets", &[])
        .await?
        .get(0);
    let staged: i64 = client
        .query_one("SELECT count(*) FROM base_media_staged_images", &[])
        .await?
        .get(0);
    let files = count_files(Path::new(root))?;
    assert_eq!(
        (assets, staged, files),
        (expected_assets, expected_staged, expected_files),
        "{label}: expected (assets={expected_assets}, staged={expected_staged}, files={expected_files}), got ({assets}, {staged}, {files})"
    );
    Ok(())
}

async fn is_private(db: &Db, asset_id: i64) -> Result<bool> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT private FROM base_media_assets WHERE id=$1",
            &[&asset_id],
        )
        .await?;
    Ok(row.get(0))
}

async fn assert_unservable(
    db: &mut Db,
    media: &Media,
    signer: &Signer,
    scope: &Scope,
    asset_id: i64,
) -> Result<()> {
    {
        let client = db.get().await?;
        assert!(matches!(
            media.stream_url(&**client, scope, asset_id).await,
            Err(MediaError::NotFound)
        ));
        assert!(matches!(
            media
                .tenant_stream_url(&**client, scope.tenant(), asset_id)
                .await,
            Err(MediaError::NotFound)
        ));
        assert!(matches!(
            media.display_url(&**client, scope, asset_id).await,
            Err(MediaError::NotFound)
        ));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let minted = signer.sign(asset_id, scope.tenant(), now + 300)?;
    assert!(matches!(
        media.open_signed_asset(db, asset_id, &minted).await,
        Err(MediaError::NotFound)
    ));
    Ok(())
}

async fn assert_servable(db: &mut Db, media: &Media, scope: &Scope, asset_id: i64) -> Result<()> {
    let url = {
        let client = db.get().await?;
        media.stream_url(&**client, scope, asset_id).await?
    };
    let token = url
        .split("token=")
        .nth(1)
        .ok_or("missing token in stream_url")?;
    let stream = media.open_signed_asset(db, asset_id, token).await?;
    assert!(stream.len > 0);
    Ok(())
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
    let signing_key = std::env::var("BILIBI_MEDIA_SIGNING_KEY")
        .ok()
        .filter(|key| key.len() == 64)
        .ok_or("set BILIBI_MEDIA_SIGNING_KEY to 64 hex characters")?;
    let signer = Signer::from_hex(Some(&signing_key));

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
    let media = app.services.get::<Media>(MEDIA_SERVICE)?;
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

    assert_counts(db, &root, 0, 0, 0, "initial").await?;

    println!("== 1. staged profile_image: unservable while staged, retry reuse/conflict, stale-save refusal, then claimed & servable");
    let profile_input = upload_with_key(
        "me.png",
        PNG,
        json!({ "kind": "profile_image" }),
        Some("req-profile-1"),
    );
    let preview = ai.plan(db, UPLOAD, &profile_input).await?;
    assert_eq!(preview["valid"], true, "{preview}");
    assert_counts(db, &root, 0, 0, 0, "after profile dry run").await?;

    let stored = ai.write(db, UPLOAD, profile_input.clone()).await?;
    let profile_asset = stored["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_eq!(stored["type"], "image/png");
    assert!(stored["expires_at"].as_str().is_some(), "{stored}");
    assert!(is_private(db, profile_asset).await?);
    assert_counts(db, &root, 1, 1, 1, "after staging profile_image").await?;
    assert_unservable(db, &media, &signer, &scope, profile_asset).await?;

    // Retry with same explicit request_key & same bytes reuses staged asset.
    let retry_explicit = ai.write(db, UPLOAD, profile_input).await?;
    assert_eq!(retry_explicit["asset_id"], profile_asset);
    assert_counts(db, &root, 1, 1, 1, "after explicit request_key retry").await?;

    // Same request_key with different bytes is refused.
    let conflict_input = upload_with_key(
        "other.png",
        &distinct_png(2),
        json!({ "kind": "profile_image" }),
        Some("req-profile-1"),
    );
    let conflict = ai.refused(db, &conflict_input).await?;
    assert!(conflict.contains("request_key"), "{conflict}");
    ai.commit_refused(db, UPLOAD, &conflict_input).await?;
    assert_counts(db, &root, 1, 1, 1, "after request_key conflict").await?;

    // Omitted request_key deduplicates by content hash.
    let unclaimed_input = upload(
        "unclaimed.png",
        &distinct_png(3),
        json!({ "kind": "profile_image" }),
    );
    let unclaimed = ai.write(db, UPLOAD, unclaimed_input.clone()).await?;
    let unclaimed_asset = unclaimed["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_ne!(unclaimed_asset, profile_asset);
    assert_counts(db, &root, 2, 2, 2, "after staging unclaimed image").await?;
    let retry_implicit = ai.write(db, UPLOAD, unclaimed_input).await?;
    assert_eq!(retry_implicit["asset_id"], unclaimed_asset);
    assert_counts(db, &root, 2, 2, 2, "after omitted request_key retry").await?;

    // Cross-destination refusal: profile_image staged asset refused by site.set & image.set.
    let cross_site_input =
        json!({ "address": "cross-site", "title": "Cross Site", "logo_asset_id": profile_asset });
    let cross_site_plan = ai
        .plan(db, "base.public.site.set", &cross_site_input)
        .await?;
    assert_eq!(cross_site_plan["valid"], false, "{cross_site_plan}");
    ai.commit_refused(db, "base.public.site.set", &cross_site_input)
        .await?;
    let cross_setting_input = json!({ "key": "branding.logo", "asset_id": profile_asset });
    let cross_setting_plan = ai
        .plan(db, "base.settings_editor.image.set", &cross_setting_input)
        .await?;
    assert_eq!(cross_setting_plan["valid"], false, "{cross_setting_plan}");
    ai.commit_refused(db, "base.settings_editor.image.set", &cross_setting_input)
        .await?;
    assert_counts(db, &root, 2, 2, 2, "after cross-destination refusals").await?;

    // Failed destination save (stale version) leaves asset private, staged & unservable.
    let profile = ai.read(db, "core.user.profile.read", json!({})).await?;
    let stale_update = json!({
        "version": "stale-version",
        "name": profile["name"],
        "email": profile["email"],
        "image_asset_id": profile_asset,
    });
    ai.commit_refused(db, "core.user.profile.update", &stale_update)
        .await?;
    assert!(is_private(db, profile_asset).await?);
    assert_counts(db, &root, 2, 2, 2, "after stale profile update").await?;
    assert_unservable(db, &media, &signer, &scope, profile_asset).await?;

    // Valid destination save claims the staged image and makes it servable.
    ai.write(
        db,
        "core.user.profile.update",
        json!({ "version": profile["version"], "name": profile["name"], "email": profile["email"], "image_asset_id": profile_asset }),
    )
    .await?;
    assert!(!is_private(db, profile_asset).await?);
    assert_counts(db, &root, 2, 1, 2, "after claiming profile_image").await?;
    assert_servable(db, &media, &scope, profile_asset).await?;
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
    println!("profile picture staged (404), retried, claimed (200) as asset {profile_asset}");

    println!("== 2. refusals: wrong type, 1 MiB + 1 byte, 8 MiB + 1 byte pre-decode, GIF, unknown kind, unknown asset");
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
    assert_counts(db, &root, 2, 1, 2, "after text refusal").await?;

    let mut large = PNG.to_vec();
    large.resize(bilibi_core::user::PROFILE_IMAGE_MAX_BYTES as usize + 1, 0);
    let over = ai
        .refused(
            db,
            &upload("big.png", &large, json!({ "kind": "profile_image" })),
        )
        .await?;
    assert!(over.contains("of at most 1048576 bytes"), "{over}");
    assert_counts(db, &root, 2, 1, 2, "after 1 MiB + 1 refusal").await?;

    let over_8m = upload(
        "huge.png",
        &vec![b'A'; INLINE_FILE_BYTES + 1],
        json!({ "kind": "profile_image" }),
    );
    let over_8m_refusal = ai.refused(db, &over_8m).await?;
    assert!(
        over_8m_refusal.contains("8 MiB") || over_8m_refusal.contains("too large"),
        "{over_8m_refusal}"
    );
    ai.commit_refused(db, UPLOAD, &over_8m).await?;
    assert_counts(db, &root, 2, 1, 2, "after 8 MiB + 1 pre-decode refusal").await?;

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
    let profile_now = ai.read(db, "core.user.profile.read", json!({})).await?;
    let profile_save = ai
        .plan(
            db,
            "core.user.profile.update",
            &json!({ "version": profile_now["version"], "name": profile_now["name"], "email": profile_now["email"], "image_asset_id": i64::MAX }),
        )
        .await?;
    assert_eq!(profile_save["valid"], false, "{profile_save}");
    assert_counts(db, &root, 2, 1, 2, "after step 2 refusals").await?;
    println!("refused with zero leftover files/rows: text, 1 MiB + 1, 8 MiB + 1, GIF, unknown kind, unknown asset");

    println!("== 3. public_site_logo: GIF staged (unservable), claimed by site.set (servable)");
    let logo = ai
        .write(
            db,
            UPLOAD,
            upload("logo.gif", GIF, json!({ "kind": "public_site_logo" })),
        )
        .await?;
    let logo_asset = logo["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_eq!(logo["type"], "image/gif");
    assert!(is_private(db, logo_asset).await?);
    assert_counts(db, &root, 3, 2, 3, "after staging logo").await?;
    assert_unservable(db, &media, &signer, &scope, logo_asset).await?;
    let site = ai
        .write(
            db,
            "base.public.site.set",
            json!({ "address": "image-walkthrough", "title": "Image walkthrough", "logo_asset_id": logo_asset }),
        )
        .await?;
    assert!(site.to_string().contains(&logo_asset.to_string()), "{site}");
    assert!(!is_private(db, logo_asset).await?);
    assert_counts(db, &root, 3, 1, 3, "after claiming logo").await?;
    assert_servable(db, &media, &scope, logo_asset).await?;
    println!("public site logo claimed as asset {logo_asset}");

    println!("== 4. setting: branding.logo staged (unservable), claimed by image.set (servable)");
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
    assert!(is_private(db, brand_asset).await?);
    assert_counts(db, &root, 4, 2, 4, "after staging branding.logo").await?;
    assert_unservable(db, &media, &signer, &scope, brand_asset).await?;
    let set = ai
        .write(
            db,
            "base.settings_editor.image.set",
            json!({ "key": "branding.logo", "asset_id": brand_asset }),
        )
        .await?;
    assert_eq!(set["asset_id"], brand_asset);
    assert!(!is_private(db, brand_asset).await?);
    assert_counts(db, &root, 4, 1, 4, "after claiming branding.logo").await?;
    assert_servable(db, &media, &scope, brand_asset).await?;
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
    assert_counts(db, &root, 4, 1, 4, "after branding.logo GIF refusal").await?;
    println!("branding.logo claimed as asset {brand_asset}; GIF refused");

    println!("== 5. viewer authorization & cross-uploader claim refusal");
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
    assert_counts(db, &root, 4, 1, 4, "after viewer dry run").await?;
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
    assert_counts(db, &root, 4, 1, 4, "after viewer forbidden refusals").await?;

    let viewer_staged = viewer
        .write(
            db,
            UPLOAD,
            upload(
                "viewer.png",
                &distinct_png(50),
                json!({ "kind": "profile_image" }),
            ),
        )
        .await?;
    let viewer_asset = viewer_staged["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_counts(db, &root, 5, 2, 5, "after viewer stages profile_image").await?;

    // ai cannot claim viewer's staged image.
    let cross_user = json!({
        "version": profile_now["version"],
        "name": profile_now["name"],
        "email": profile_now["email"],
        "image_asset_id": viewer_asset,
    });
    let cross_user_plan = ai.plan(db, "core.user.profile.update", &cross_user).await?;
    assert_eq!(cross_user_plan["valid"], false, "{cross_user_plan}");
    ai.commit_refused(db, "core.user.profile.update", &cross_user)
        .await?;
    assert!(is_private(db, viewer_asset).await?);
    assert_counts(db, &root, 5, 2, 5, "after cross-uploader claim refusal").await?;
    println!("viewer: own picture ok, logo/brand refused, cross-uploader claim refused");

    println!("== 6. expiry refusal & cleanup_staged_images removes row + disk file");
    db.get()
        .await?
        .execute(
            "UPDATE base_media_staged_images SET expires_at = now() - interval '1 second' WHERE media_asset_id = $1",
            &[&unclaimed_asset],
        )
        .await?;
    let expired_claim = json!({
        "version": profile_now["version"],
        "name": profile_now["name"],
        "email": profile_now["email"],
        "image_asset_id": unclaimed_asset,
    });
    let expired_plan = ai
        .plan(db, "core.user.profile.update", &expired_claim)
        .await?;
    assert_eq!(expired_plan["valid"], false, "{expired_plan}");
    ai.commit_refused(db, "core.user.profile.update", &expired_claim)
        .await?;
    let cleaned = media.cleanup_staged_images(db, 1).await?;
    assert_eq!(cleaned.removed, 1);
    assert_eq!(cleaned.file_failures, 0);
    assert_counts(db, &root, 4, 1, 4, "after expired cleanup").await?;

    // Clean viewer's staged upload before quota checks.
    db.get()
        .await?
        .execute(
            "UPDATE base_media_staged_images SET expires_at = now() - interval '1 second' WHERE media_asset_id = $1",
            &[&viewer_asset],
        )
        .await?;
    let cleaned_viewer = media.cleanup_staged_images(db, 1).await?;
    assert_eq!(cleaned_viewer.removed, 1);
    assert_eq!(cleaned_viewer.file_failures, 0);
    assert_counts(db, &root, 3, 0, 3, "after cleaning viewer stage").await?;
    println!("expired staged image refused by save and removed (DB + disk)");

    println!(
        "== 7. per-uploader (10) and per-tenant (30) caps, opportunistic sweep & tenant isolation"
    );
    let mut ai_staged_ids = Vec::new();
    for idx in 0..MAX_STAGED_PER_UPLOADER {
        let res = ai
            .write(
                db,
                UPLOAD,
                upload(
                    &format!("ai-{idx}.png"),
                    &distinct_png(100 + idx as u32),
                    json!({ "kind": "profile_image" }),
                ),
            )
            .await?;
        ai_staged_ids.push(res["asset_id"].as_i64().ok_or("no asset_id")?);
    }
    assert_counts(db, &root, 13, 10, 13, "at uploader cap (10)").await?;

    let eleventh = upload(
        "ai-11.png",
        &distinct_png(199),
        json!({ "kind": "profile_image" }),
    );
    let cap_err = ai.refused(db, &eleventh).await?;
    assert!(cap_err.contains("too many pending"), "{cap_err}");
    ai.commit_refused(db, UPLOAD, &eleventh).await?;
    assert_counts(db, &root, 13, 10, 13, "after 11th uploader refusal").await?;

    // Expire one of ai's staged rows -> 11th sweeps it opportunistically and succeeds.
    db.get()
        .await?
        .execute(
            "UPDATE base_media_staged_images SET expires_at = now() - interval '1 second' WHERE media_asset_id = $1",
            &[&ai_staged_ids[0]],
        )
        .await?;
    ai.write(db, UPLOAD, eleventh).await?;
    assert_counts(db, &root, 13, 10, 13, "after opportunistic sweep + 11th").await?;

    // Fill tenant 1 up to MAX_STAGED_PER_TENANT (30) across viewer + manager.
    let (mgr_scope, mgr_access, mgr_claims) =
        connect(db, &app, "manager@example.test", "Manager images").await?;
    let mgr_authority = AgentAuthority {
        access: &mgr_access,
        claims: mgr_claims,
    };
    let manager = Connector {
        scope: &mgr_scope,
        authority: &mgr_authority,
        ..ai
    };
    for idx in 0..MAX_STAGED_PER_UPLOADER {
        viewer
            .write(
                db,
                UPLOAD,
                upload(
                    &format!("v-{idx}.png"),
                    &distinct_png(200 + idx as u32),
                    json!({ "kind": "profile_image" }),
                ),
            )
            .await?;
    }
    for idx in 0..MAX_STAGED_PER_UPLOADER {
        manager
            .write(
                db,
                UPLOAD,
                upload(
                    &format!("m-{idx}.png"),
                    &distinct_png(300 + idx as u32),
                    json!({ "kind": "profile_image" }),
                ),
            )
            .await?;
    }
    assert_counts(
        db,
        &root,
        3 + MAX_STAGED_PER_TENANT,
        MAX_STAGED_PER_TENANT,
        3 + MAX_STAGED_PER_TENANT,
        "at tenant cap (30)",
    )
    .await?;

    // 4th tenant-1 account (staff) is refused by tenant cap before writing row/file.
    let (staff_scope, staff_access, staff_claims) =
        connect(db, &app, "staff@example.test", "Staff images").await?;
    let staff_authority = AgentAuthority {
        access: &staff_access,
        claims: staff_claims,
    };
    let staff = Connector {
        scope: &staff_scope,
        authority: &staff_authority,
        ..ai
    };
    let staff_input = upload(
        "staff.png",
        &distinct_png(400),
        json!({ "kind": "profile_image" }),
    );
    let tenant_cap_err = staff.refused(db, &staff_input).await?;
    assert!(
        tenant_cap_err.contains("too many pending"),
        "{tenant_cap_err}"
    );
    staff.commit_refused(db, UPLOAD, &staff_input).await?;
    assert_counts(db, &root, 33, 30, 33, "after tenant-1 cap refusal").await?;

    // Tenant 2 is unaffected by tenant 1's cap.
    let (t2_scope, t2_access, t2_claims) =
        connect(db, &app, "manager@other.example.test", "Tenant 2 images").await?;
    let t2_authority = AgentAuthority {
        access: &t2_access,
        claims: t2_claims,
    };
    let tenant2 = Connector {
        scope: &t2_scope,
        authority: &t2_authority,
        ..ai
    };
    let t2_staged = tenant2
        .write(
            db,
            UPLOAD,
            upload(
                "t2.png",
                &distinct_png(500),
                json!({ "kind": "profile_image" }),
            ),
        )
        .await?;
    let _t2_asset = t2_staged["asset_id"].as_i64().ok_or("no asset_id")?;
    assert_counts(db, &root, 34, 31, 34, "after tenant-2 upload").await?;

    println!("== 8. cross-tenant claim refusal");
    let t2_profile = tenant2
        .read(db, "core.user.profile.read", json!({}))
        .await?;
    let cross_tenant_claim = json!({
        "version": t2_profile["version"],
        "name": t2_profile["name"],
        "email": t2_profile["email"],
        "image_asset_id": ai_staged_ids[1],
    });
    let cross_tenant_plan = tenant2
        .plan(db, "core.user.profile.update", &cross_tenant_claim)
        .await?;
    assert_eq!(cross_tenant_plan["valid"], false, "{cross_tenant_plan}");
    tenant2
        .commit_refused(db, "core.user.profile.update", &cross_tenant_claim)
        .await?;
    assert!(is_private(db, ai_staged_ids[1]).await?);
    assert_counts(db, &root, 34, 31, 34, "after cross-tenant claim refusal").await?;
    println!("cross-tenant staged claim refused with zero state change");

    // Tidy up staged rows from quota test before replacement-loop & byte-quota proofs.
    db.get()
        .await?
        .execute(
            "UPDATE base_media_staged_images SET expires_at = now() - interval '1 second'",
            &[],
        )
        .await?;
    let final_t1 = media.cleanup_staged_images(db, 1).await?;
    let final_t2 = media.cleanup_staged_images(db, 2).await?;
    assert_eq!((final_t1.removed, final_t1.file_failures), (30, 0));
    assert_eq!((final_t2.removed, final_t2.file_failures), (1, 0));
    assert_counts(db, &root, 3, 0, 3, "after stage-cap cleanup").await?;
    println!("quotas (10/uploader, 30/tenant), opportunistic sweep, tenant isolation & cleanup ok");

    println!("== 9. replacement loop (> pending cap), retired cleanup & durable 16 MiB byte quota");
    let mut prev_profile_asset = profile_asset;
    for cycle in 0..12_u32 {
        let next = ai
            .write(
                db,
                UPLOAD,
                upload(
                    &format!("replace-{cycle}.png"),
                    &distinct_png(600 + cycle),
                    json!({ "kind": "profile_image" }),
                ),
            )
            .await?;
        let next_id = next["asset_id"].as_i64().ok_or("no asset_id")?;
        let p = ai.read(db, "core.user.profile.read", json!({})).await?;
        ai.write(
            db,
            "core.user.profile.update",
            json!({
                "version": p["version"],
                "name": p["name"],
                "email": p["email"],
                "image_asset_id": next_id,
            }),
        )
        .await?;
        // Replaced asset stays servable while inside its signed-stream grace period.
        assert_servable(db, &media, &scope, prev_profile_asset).await?;
        prev_profile_asset = next_id;
    }
    // 12 replacements queued 12 retired assets alongside the 3 active slot assets.
    assert_counts(db, &root, 15, 0, 15, "after 12 claim-and-replace cycles").await?;
    let retired_count: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_media_retired_images WHERE tenant_id = 1",
            &[],
        )
        .await?
        .get(0);
    assert_eq!(retired_count, 12);

    // Advance delete_after and sweep retired images -> only the 3 active assets remain on DB & disk.
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((swept.removed, swept.file_failures), (12, 0));
    assert_counts(
        db,
        &root,
        3,
        0,
        3,
        "after retired cleanup (12 cycles bounded to 3)",
    )
    .await?;

    // Rapid 1 MiB replacement loop hits durable 16 MiB uploader byte quota before delete_after passes.
    let one_mib = bilibi_core::user::PROFILE_IMAGE_MAX_BYTES as usize;
    for cycle in 0..15_u32 {
        let next = ai
            .write(
                db,
                UPLOAD,
                upload(
                    &format!("mib-{cycle}.png"),
                    &sized_png(700 + cycle, one_mib),
                    json!({ "kind": "profile_image" }),
                ),
            )
            .await?;
        let next_id = next["asset_id"].as_i64().ok_or("no asset_id")?;
        let p = ai.read(db, "core.user.profile.read", json!({})).await?;
        ai.write(
            db,
            "core.user.profile.update",
            json!({
                "version": p["version"],
                "name": p["name"],
                "email": p["email"],
                "image_asset_id": next_id,
            }),
        )
        .await?;
    }
    // 3 original slots (1 now retired) + 15 x 1 MiB (14 retired + 1 active) = 18 assets.
    assert_counts(db, &root, 18, 0, 18, "at 15 MiB + active slots").await?;
    let over_quota_input = upload(
        "mib-16.png",
        &sized_png(799, one_mib),
        json!({ "kind": "profile_image" }),
    );
    let quota_err = ai.refused(db, &over_quota_input).await?;
    assert!(quota_err.contains("image storage quota"), "{quota_err}");
    ai.commit_refused(db, UPLOAD, &over_quota_input).await?;
    assert_counts(db, &root, 18, 0, 18, "after 16 MiB byte-quota refusal").await?;

    // Once delete_after passes, the next upload opportunistically sweeps retired images and succeeds.
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let recovered = ai.write(db, UPLOAD, over_quota_input).await?;
    let recovered_id = recovered["asset_id"].as_i64().ok_or("no asset_id")?;
    // 15 retired assets swept, 3 active + 1 newly staged = 4 assets.
    assert_counts(
        db,
        &root,
        4,
        1,
        4,
        "after opportunistic retired sweep + upload",
    )
    .await?;
    let p = ai.read(db, "core.user.profile.read", json!({})).await?;
    ai.write(
        db,
        "core.user.profile.update",
        json!({
            "version": p["version"],
            "name": p["name"],
            "email": p["email"],
            "image_asset_id": recovered_id,
        }),
    )
    .await?;
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_one = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((swept_one.removed, swept_one.file_failures), (1, 0));
    assert_counts(
        db,
        &root,
        3,
        0,
        3,
        "after claiming recovered upload & sweeping previous",
    )
    .await?;
    println!("replacement loop (12 cycles), 16 MiB byte-quota refusal, and opportunistic retired sweep ok");

    println!("== 10. shared slot refcount & clear/remove retirement across all three destinations");
    // Share brand_asset across both branding.logo and ai's profile_image.
    let p = ai.read(db, "core.user.profile.read", json!({})).await?;
    ai.write(
        db,
        "core.user.profile.update",
        json!({
            "version": p["version"],
            "name": p["name"],
            "email": p["email"],
            "image_asset_id": brand_asset,
        }),
    )
    .await?;
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_prev = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((swept_prev.removed, swept_prev.file_failures), (1, 0));
    assert_counts(db, &root, 2, 0, 2, "logo_asset + shared brand_asset").await?;

    // Removing profile_image does NOT retire brand_asset while branding.logo still owns it.
    ai.write(db, "core.user.profile.remove_image", json!({}))
        .await?;
    let retired_while_shared: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_media_retired_images WHERE media_asset_id = $1",
            &[&brand_asset],
        )
        .await?
        .get(0);
    assert_eq!(retired_while_shared, 0);
    assert_servable(db, &media, &scope, brand_asset).await?;

    // Removing branding.logo and public_site_logo releases both remaining slots -> retired & swept.
    ai.write(
        db,
        "base.settings_editor.image.remove",
        json!({ "key": "branding.logo" }),
    )
    .await?;
    ai.write(
        db,
        "base.public.site.set",
        json!({ "address": "image-walkthrough", "title": "Image walkthrough", "remove_logo": true }),
    )
    .await?;
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_all = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((swept_all.removed, swept_all.file_failures), (2, 0));
    assert_counts(
        db,
        &root,
        0,
        0,
        0,
        "after clearing all slots & sweeping retired",
    )
    .await?;
    println!("shared slot refcount and clear/remove retirement ok");

    println!("== 11. pre-upgrade backfill adoption, adopted-asset quota, shared-asset & unslotted live-owner guard");
    // Seed 4 unslotted pre-upgrade public assets directly (as before the backfill migrations).
    let legacy_profile = media
        .put_public_raster_image(
            db,
            &scope,
            "profile-images",
            Upload {
                filename: "legacy-profile.png".into(),
                bytes: sized_png(901, one_mib),
            },
            bilibi_core::user::PROFILE_IMAGE_MAX_BYTES,
        )
        .await?
        .id;
    let legacy_logo = media
        .put_public_image(
            db,
            &scope,
            "public-site",
            Upload {
                filename: "legacy-logo.png".into(),
                bytes: sized_png(902, one_mib),
            },
            1_048_576,
        )
        .await?
        .id;
    let legacy_brand = media
        .put_public_raster_image(
            db,
            &scope,
            "branding",
            Upload {
                filename: "legacy-brand.png".into(),
                bytes: sized_png(903, one_mib),
            },
            1_048_576,
        )
        .await?
        .id;
    let legacy_company = media
        .put_public_raster_image(
            db,
            &scope,
            "company-identity-images",
            Upload {
                filename: "legacy-company.png".into(),
                bytes: sized_png(904, one_mib),
            },
            bilibi_core::company::IDENTITY_IMAGE_MAX_BYTES,
        )
        .await?
        .id;
    {
        let client = db.get().await?;
        // Simulate a legacy pre-scan asset with NULL created_by_id on public_sites.
        client
            .execute(
                "UPDATE base_media_assets SET created_by_id = NULL WHERE id = $1",
                &[&legacy_logo],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
                 VALUES('ui.profile_image_asset_id',1,'user',$1,$2,false) \
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
                &[&scope.user(), &json!(legacy_profile)],
            )
            .await?;
        client
            .execute(
                "UPDATE public_sites SET logo_asset_id = $1 WHERE tenant_id = 1",
                &[&legacy_logo],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
                 VALUES('branding.logo',0,'global',0,$1,false) \
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
                &[&json!(legacy_brand)],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
                 VALUES('company.identity_image_asset_id',1,'company',1,$1,false) \
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
                &[&json!(legacy_company)],
            )
            .await?;
        let slots_before: i64 = client
            .query_one("SELECT count(*) FROM base_media_image_slots", &[])
            .await?
            .get(0);
        assert_eq!(slots_before, 0);
        // Re-run the four real backfill migrations through bilibi_database::migrate.
        client
            .execute(
                "DELETE FROM bilibi_migrations WHERE version IN ( \
                 'core-user-045-profile-image-slots-backfill', \
                 'base-public-004-image-slots-backfill', \
                 'base-settings-editor-001-image-slots-backfill', \
                 'base-settings-editor-002-company-identity-image-slots-backfill')",
                &[],
            )
            .await?;
    }
    bilibi_database::migrate(db, &bilibi_web::modules()?).await?;
    {
        let client = db.get().await?;
        let adopted: Vec<(String, String, i64)> = client
            .query(
                "SELECT destination_kind, target_key, media_asset_id \
                 FROM base_media_image_slots WHERE tenant_id = 1 \
                 ORDER BY destination_kind, target_key",
                &[],
            )
            .await?
            .into_iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        assert_eq!(
            adopted,
            vec![
                (
                    "profile_image".into(),
                    format!("user:{}", scope.user()),
                    legacy_profile,
                ),
                ("public_site_logo".into(), String::new(), legacy_logo),
                (
                    "setting".into(),
                    "company:1:company.identity_image_asset_id".into(),
                    legacy_company,
                ),
                (
                    "setting".into(),
                    "global:0:branding.logo".into(),
                    legacy_brand,
                ),
            ]
        );
    }
    assert_counts(db, &root, 4, 0, 4, "after backfill migration adoption").await?;

    // Adopted assets count toward uploader's 16 MiB quota: ai owns 3 MiB (legacy_profile +
    // legacy_brand + legacy_company), so 13 more 1 MiB replacements fill 16 MiB and the 14th is refused.
    for cycle in 0..13_u32 {
        let next = ai
            .write(
                db,
                UPLOAD,
                upload(
                    &format!("post-upgrade-{cycle}.png"),
                    &sized_png(920 + cycle, one_mib),
                    json!({ "kind": "profile_image" }),
                ),
            )
            .await?;
        let next_id = next["asset_id"].as_i64().ok_or("no asset_id")?;
        let p = ai.read(db, "core.user.profile.read", json!({})).await?;
        ai.write(
            db,
            "core.user.profile.update",
            json!({
                "version": p["version"],
                "name": p["name"],
                "email": p["email"],
                "image_asset_id": next_id,
            }),
        )
        .await?;
    }
    assert_counts(
        db,
        &root,
        17,
        0,
        17,
        "adopted 3 MiB + 13 MiB replacements = 16 MiB",
    )
    .await?;
    let fourteenth = upload(
        "post-upgrade-14.png",
        &sized_png(999, one_mib),
        json!({ "kind": "profile_image" }),
    );
    let adopted_quota_err = ai.refused(db, &fourteenth).await?;
    assert!(
        adopted_quota_err.contains("image storage quota"),
        "{adopted_quota_err}"
    );
    ai.commit_refused(db, UPLOAD, &fourteenth).await?;
    assert_counts(
        db,
        &root,
        17,
        0,
        17,
        "after 14th refusal with adopted assets",
    )
    .await?;

    // Sweeping retired assets removes legacy_profile + 12 replaced uploads, keeping 4 active.
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_adopted = media.cleanup_retired_images(db, 1).await?;
    assert_eq!(
        (swept_adopted.removed, swept_adopted.file_failures),
        (13, 0)
    );
    assert_counts(
        db,
        &root,
        4,
        0,
        4,
        "after sweeping replaced adopted profile",
    )
    .await?;

    // User picks the existing public_site_logo as their profile picture, then clears profile_image:
    // public_sites.logo_asset_id must NEVER be retired or deleted.
    let p = ai.read(db, "core.user.profile.read", json!({})).await?;
    ai.write(
        db,
        "core.user.profile.update",
        json!({
            "version": p["version"],
            "name": p["name"],
            "email": p["email"],
            "image_asset_id": legacy_logo,
        }),
    )
    .await?;
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_one = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((swept_one.removed, swept_one.file_failures), (1, 0));
    assert_counts(
        db,
        &root,
        3,
        0,
        3,
        "legacy_logo shared + legacy_brand + legacy_company",
    )
    .await?;

    ai.write(db, "core.user.profile.remove_image", json!({}))
        .await?;
    assert_servable(db, &media, &scope, legacy_logo).await?;

    // Even if legacy_logo's slot row were absent and a stale retirement row were due,
    // cleanup_retired_images refuses to delete it because Logo::referenced_assets still names it.
    {
        let client = db.get().await?;
        client
            .execute(
                "DELETE FROM base_media_image_slots WHERE tenant_id = 1 AND media_asset_id = $1",
                &[&legacy_logo],
            )
            .await?;
        client
            .execute(
                "INSERT INTO base_media_retired_images(media_asset_id, tenant_id, uploaded_by_id, delete_after) \
                 VALUES($1, 1, NULL, now() - interval '1 second') ON CONFLICT (media_asset_id) DO NOTHING",
                &[&legacy_logo],
            )
            .await?;
    }
    let guarded = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((guarded.removed, guarded.file_failures), (0, 0));
    let stale_retired: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_media_retired_images WHERE media_asset_id = $1",
            &[&legacy_logo],
        )
        .await?
        .get(0);
    assert_eq!(stale_retired, 0);
    assert_servable(db, &media, &scope, legacy_logo).await?;
    assert_counts(db, &root, 3, 0, 3, "live-owner guard preserved legacy_logo").await?;

    // Share adopted legacy_company with profile_image, then clear profile_image:
    // company.identity_image_asset_id still owns legacy_company so it must never be retired or deleted.
    let p = ai.read(db, "core.user.profile.read", json!({})).await?;
    ai.write(
        db,
        "core.user.profile.update",
        json!({
            "version": p["version"],
            "name": p["name"],
            "email": p["email"],
            "image_asset_id": legacy_company,
        }),
    )
    .await?;
    ai.write(db, "core.user.profile.remove_image", json!({}))
        .await?;
    let retired_company_while_shared: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_media_retired_images WHERE media_asset_id = $1",
            &[&legacy_company],
        )
        .await?
        .get(0);
    assert_eq!(retired_company_while_shared, 0);
    assert_servable(db, &media, &scope, legacy_company).await?;
    assert_counts(
        db,
        &root,
        3,
        0,
        3,
        "clearing profile_image kept shared legacy_company",
    )
    .await?;

    // Replacing company.identity_image_asset_id retires and cleans up legacy_company after delete_after.
    let company_replacement = ai
        .write(
            db,
            UPLOAD,
            upload(
                "company-replacement.png",
                &distinct_png(950),
                json!({
                    "kind": "setting",
                    "scope": "company",
                    "company_id": 1,
                    "key": "company.identity_image_asset_id",
                }),
            ),
        )
        .await?;
    let company_replacement_id = company_replacement["asset_id"]
        .as_i64()
        .ok_or("no asset_id")?;
    ai.write(
        db,
        "base.settings_editor.image.set",
        json!({
            "scope": "company",
            "company_id": 1,
            "key": "company.identity_image_asset_id",
            "asset_id": company_replacement_id,
        }),
    )
    .await?;
    let retired_legacy_company: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_media_retired_images WHERE media_asset_id = $1",
            &[&legacy_company],
        )
        .await?
        .get(0);
    assert_eq!(retired_legacy_company, 1);
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_company_old = media.cleanup_retired_images(db, 1).await?;
    assert_eq!(
        (swept_company_old.removed, swept_company_old.file_failures),
        (1, 0)
    );
    assert_unservable(db, &media, &signer, &scope, legacy_company).await?;
    assert_servable(db, &media, &scope, company_replacement_id).await?;
    assert_counts(
        db,
        &root,
        3,
        0,
        3,
        "after replacing company.identity_image_asset_id and sweeping legacy_company",
    )
    .await?;

    // Clearing company.identity_image_asset_id retires and cleans up its replacement after delete_after.
    ai.write(
        db,
        "base.settings_editor.image.remove",
        json!({
            "scope": "company",
            "company_id": 1,
            "key": "company.identity_image_asset_id",
        }),
    )
    .await?;
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let swept_company_clear = media.cleanup_retired_images(db, 1).await?;
    assert_eq!(
        (
            swept_company_clear.removed,
            swept_company_clear.file_failures
        ),
        (1, 0)
    );
    assert_unservable(db, &media, &signer, &scope, company_replacement_id).await?;
    assert_counts(
        db,
        &root,
        2,
        0,
        2,
        "after clearing company.identity_image_asset_id and sweeping replacement",
    )
    .await?;

    // Clearing the unslotted public_site_logo and branding.logo still retires & deletes both via previous_asset_id.
    ai.write(
        db,
        "base.public.site.set",
        json!({ "address": "image-walkthrough", "title": "Image walkthrough", "remove_logo": true }),
    )
    .await?;
    ai.write(
        db,
        "base.settings_editor.image.remove",
        json!({ "key": "branding.logo" }),
    )
    .await?;
    db.get()
        .await?
        .execute(
            "UPDATE base_media_retired_images SET delete_after = now() - interval '1 second' WHERE tenant_id = 1",
            &[],
        )
        .await?;
    let final_sweep = media.cleanup_retired_images(db, 1).await?;
    assert_eq!((final_sweep.removed, final_sweep.file_failures), (2, 0));
    assert_counts(
        db,
        &root,
        0,
        0,
        0,
        "after clearing unslotted legacy_logo & legacy_brand",
    )
    .await?;
    println!(
        "upgrade backfill, adopted-asset quota, shared-asset protection & live-owner guard ok"
    );

    println!("image-upload-walkthrough ok");
    Ok(())
}
