//! Public image destinations and the AI Connect upload that stages an image
//! for one of them (`base.media.image.upload`). A module whose save takes a
//! Media asset id for an image (a profile picture, a public site logo, an
//! image setting) contributes an `ImageDestination` under the name an agent
//! gives as `for.kind`. Its owner checks the caller may change that image
//! and says how the page stores it (directory, size limit, types), so the
//! upload keeps the page's limits without Media depending on the owner.
//! Staged uploads stay private and unservable until the destination's own save
//! claims them inside its transaction (`Media::claim_image`).
mod claim;
mod cleanup;
mod staged;

pub use claim::ImageClaim;
pub use staged::{
    MAX_IMAGE_BYTES_PER_TENANT, MAX_IMAGE_BYTES_PER_UPLOADER, MAX_STAGED_PER_TENANT,
    MAX_STAGED_PER_UPLOADER, STAGED_IMAGE_TTL,
};

use crate::{Error, Media, Upload};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::{
    json::Output, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    PrepareFuture, WriteHandler, DEFINITIONS, INLINE_FILE_BASE64, INLINE_FILE_BYTES, SIGNED_IN,
};
use bilibi_database::{Db, MutationTransaction};
use bilibi_module_registry::{
    Catalog, Consumer, Contribution, Entry, Module, Provenance, RegistryError,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use staged::{sha256_hex, InspectRequest, StageRequest};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};
use tokio_postgres::GenericClient;

/// Contribution namespace: `Contribution::new(IMAGE_DESTINATIONS,
/// "profile_image", provenance, &ImageDestination { owner: &OWNER })`. The id
/// is what an agent names as `for.kind`.
pub const IMAGE_DESTINATIONS: &str = "base/media.image-destinations";
const UPLOAD: &str = "base.media.image.upload";

/// The image types a destination's page accepts.
#[derive(Clone, Copy, Debug)]
pub enum ImageTypes {
    /// PNG, JPEG or WebP ([`Media::put_public_raster_image`]).
    Raster,
    /// PNG, JPEG, GIF or WebP ([`Media::put_public_image`]).
    RasterOrGif,
}
impl ImageTypes {
    pub(crate) fn mime_types(self) -> &'static [&'static str] {
        match self {
            Self::Raster => crate::RASTER_IMAGES,
            Self::RasterOrGif => crate::PUBLIC_IMAGES,
        }
    }
    fn words(self) -> &'static str {
        match self {
            Self::Raster => "a PNG, JPEG or WebP image",
            Self::RasterOrGif => "a PNG, JPEG, GIF or WebP image",
        }
    }
}

/// How the destination's page stores its image: the same values it passes to
/// `put_public_image` or `put_public_raster_image`.
#[derive(Clone, Copy, Debug)]
pub struct ImageRules {
    pub directory: &'static str,
    pub max_bytes: u64,
    pub types: ImageTypes,
}

pub type RulesFuture<'a> =
    Pin<Box<dyn Future<Output = bilibi_agent_api::Result<ImageRules>> + Send + 'a>>;
pub type ReferencedFuture<'a> =
    Pin<Box<dyn Future<Output = bilibi_database::Result<Vec<i64>>> + Send + 'a>>;

/// The module that owns a destination's save.
pub trait ImageOwner: Send + Sync {
    /// One line for the agent: which image this is and what else `for`
    /// names (a setting's `key`, say).
    fn describe(&self) -> &'static str;
    /// JSON Schema properties `for` takes besides `kind`; none by default.
    fn target_properties(&self) -> Value {
        json!({})
    }
    /// Canonical destination target key (for example a user's profile slot or
    /// a setting's scope, company and key) that scopes staged uploads,
    /// idempotency and destination ownership; empty by default.
    fn target_key(&self, _scope: &Scope, _target: &Value) -> bilibi_agent_api::Result<String> {
        Ok(String::new())
    }
    /// Checks, as the save does, that the caller may change this image now,
    /// and says how it is stored. `target` is the operation's `for` object.
    fn rules<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        target: &'a Value,
    ) -> RulesFuture<'a>;
    /// Returns the subset of `asset_ids` currently referenced by this
    /// destination's live records in `tenant`. Checked before retiring or
    /// deleting an image asset so cleanup never removes a live reference.
    fn referenced_assets<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _tenant: i64,
        _asset_ids: &'a [i64],
    ) -> ReferencedFuture<'a> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Contribution payload under [`IMAGE_DESTINATIONS`].
pub struct ImageDestination {
    pub owner: &'static dyn ImageOwner,
}

fn valid_kind(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= 64
        && kind
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}
fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        entry.get::<ImageDestination>()?;
        if !valid_kind(entry.id) {
            return Err(RegistryError::Contribution(format!(
                "invalid media image destination {} at {}:{}",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<ImageDestination>(IMAGE_DESTINATIONS, "base/media", validate) }

type Owners = BTreeMap<&'static str, &'static dyn ImageOwner>;
struct Bound {
    media: Arc<Media>,
    owners: Owners,
}
static BOUND: OnceLock<Bound> = OnceLock::new();

/// Binds the upload at boot. As for subject owners, a destination from a
/// module that does not depend on `base/media` fails the boot.
pub(crate) fn bind(media: Arc<Media>) -> bilibi_module_registry::Result<()> {
    let modules = bilibi_module_registry::discover()?;
    let catalog = Catalog::discover(&modules)?;
    let owners = owners(&catalog, &modules)?;
    BOUND
        .set(Bound { media, owners })
        .map_err(|_| RegistryError::Service("duplicate media image upload binding".into()))
}
fn owners(catalog: &Catalog, modules: &[&Module]) -> bilibi_module_registry::Result<Owners> {
    let mut owners = Owners::new();
    for entry in catalog.entries::<ImageDestination>(IMAGE_DESTINATIONS)? {
        let depends = modules.iter().any(|module| {
            module.id == entry.provenance.module && module.dependencies.contains(&"base/media")
        });
        if !depends {
            return Err(RegistryError::Contribution(format!(
                "media image destination {} at {}:{} is contributed by a module that does not depend on base/media",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        }
        owners.insert(entry.id, entry.get::<ImageDestination>()?.owner);
    }
    Ok(owners)
}
fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(bilibi_database::Error::Internal.into())
}

/// Queries every registered [`ImageOwner`] for the subset of `asset_ids` still
/// referenced by live records in `tenant`. Fails closed if image destinations
/// are not bound.
pub(super) async fn owner_referenced_assets(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    asset_ids: &[i64],
) -> crate::Result<BTreeSet<i64>> {
    if asset_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let owners = &BOUND.get().ok_or(bilibi_database::Error::Internal)?.owners;
    let mut found = BTreeSet::new();
    for owner in owners.values() {
        for id in owner.referenced_assets(client, tenant, asset_ids).await? {
            found.insert(id);
        }
    }
    Ok(found)
}

/// The destination `for.kind` names, with its canonical kind and `for` object.
fn destination(
    input: &Value,
) -> bilibi_agent_api::Result<(&'static dyn ImageOwner, &'static str, &Value)> {
    let target = &input["for"];
    let kind = target["kind"].as_str().unwrap_or_default();
    let owners = &bound()?.owners;
    let (&canonical_kind, &owner) = owners.get_key_value(kind).ok_or_else(|| {
        let kinds = owners.keys().copied().collect::<Vec<_>>().join(", ");
        bilibi_agent_api::invalid("for.kind", format!("must be one of: {kinds}"))
    })?;
    Ok((owner, canonical_kind, target))
}

fn too_large() -> bilibi_agent_api::Error {
    bilibi_agent_api::invalid(
        "content",
        format!("must be at most 8 MiB ({INLINE_FILE_BYTES} bytes) decoded"),
    )
}

/// The decoded file the input carries, bounded before base64 decoding.
fn file(input: &Value) -> bilibi_agent_api::Result<Upload> {
    let filename = input["file_name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| bilibi_agent_api::invalid("file_name", "is needed with content"))?;
    let content = input["content"]
        .as_str()
        .ok_or_else(|| bilibi_agent_api::invalid("content", "is needed: the image as base64"))?;
    let padding = content
        .as_bytes()
        .iter()
        .rev()
        .take(2)
        .take_while(|&&b| b == b'=')
        .count();
    if content.len() > INLINE_FILE_BASE64 || (content.len() == INLINE_FILE_BASE64 && padding == 0) {
        return Err(too_large());
    }
    let bytes = STANDARD
        .decode(content)
        .map_err(|_| bilibi_agent_api::invalid("content", "is not valid base64"))?;
    if bytes.len() > INLINE_FILE_BYTES {
        return Err(too_large());
    }
    Ok(Upload {
        filename: filename.to_owned(),
        bytes,
    })
}

fn request_key(input: &Value) -> bilibi_agent_api::Result<Option<String>> {
    let Some(raw) = input.get("request_key") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let Some(text) = raw.as_str() else {
        return Err(bilibi_agent_api::invalid(
            "request_key",
            "must be a string of 1 to 128 characters",
        ));
    };
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(bilibi_agent_api::invalid(
            "request_key",
            "must be 1 to 128 printable characters",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn stored_request_key(explicit: Option<&str>, content_sha256: &str) -> String {
    match explicit {
        Some(key) => format!("key:{key}"),
        None => format!("sha:{content_sha256}"),
    }
}

/// A refusal of the file in the words the agent can act on; other failures
/// keep their shared meaning.
pub(super) fn refusal(error: Error, rules: &ImageRules) -> bilibi_agent_api::Error {
    match error {
        Error::InvalidSize => bilibi_agent_api::invalid(
            "content",
            format!(
                "must be {} of at most {} bytes",
                rules.types.words(),
                rules.max_bytes
            ),
        ),
        Error::DisallowedType | Error::InvalidUpload => {
            bilibi_agent_api::invalid("content", format!("must be {}", rules.types.words()))
        }
        Error::RequestKeyConflict => bilibi_agent_api::invalid(
            "request_key",
            "was already used for a different pending upload; use a new request_key or wait for it to expire",
        ),
        Error::TooManyStagedImages => bilibi_agent_api::invalid(
            "content",
            "too many pending image uploads; save an existing upload or wait for older ones to expire",
        ),
        Error::ImageStorageQuotaExceeded => bilibi_agent_api::invalid(
            "content",
            "image storage quota reached; wait for replaced or expired images to clean up before uploading another",
        ),
        Error::Held => bilibi_agent_api::invalid(
            "request_key",
            "a previous upload with this request_key is under a legal hold; use a new request_key",
        ),
        Error::Database(error) => error.into(),
        Error::ScanningRequired => bilibi_agent_api::invalid("content", error.to_string()),
        _ => bilibi_agent_api::invalid(
            "content",
            "could not be stored; ask your administrator to check the media settings",
        ),
    }
}
/// A refusal kept in a prepared snapshot for the preview or commit to answer.
fn kept(error: bilibi_agent_api::Error) -> bilibi_agent_api::Result<Option<Value>> {
    match error {
        bilibi_agent_api::Error::InvalidInput(fields) => Ok(Some(json!({"fields": fields}))),
        error => Err(error),
    }
}
fn answered(prepared: Option<&Value>) -> bilibi_agent_api::Result<&Value> {
    let prepared = prepared.ok_or_else(|| {
        bilibi_agent_api::invalid(
            "content",
            "was not checked; send it through plan and commit",
        )
    })?;
    match prepared.get("fields") {
        Some(fields) => Err(bilibi_agent_api::Error::InvalidInput(
            serde_json::from_value(fields.clone())
                .map_err(|_| bilibi_agent_api::Error::from(bilibi_database::Error::Internal))?,
        )),
        None => Ok(prepared),
    }
}

/// The destination's rules, decided on a connection of `db` that is
/// released again before any file work.
async fn rules_on(
    db: &mut Db,
    scope: &Scope,
    owner: &'static dyn ImageOwner,
    target: &Value,
) -> bilibi_agent_api::Result<ImageRules> {
    let client = db.get().await.map_err(bilibi_database::Error::from)?;
    owner.rules(&**client, scope, target).await
}

struct ImageUpload;
impl WriteHandler for ImageUpload {
    fn owner(&self) -> &'static str {
        "base/media"
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "media_asset",
            id_pointer: "/asset_id",
        })
    }
    fn inline_file_len(&self, input: &Value) -> usize {
        input["content"].as_str().map_or(0, str::len)
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> Pin<Box<dyn Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>> {
        Box::pin(async {
            Err(bilibi_agent_api::invalid(
                "content",
                "cannot go through a review card; use plan and commit",
            ))
        })
    }
    fn prepares_preview(&self) -> bool {
        true
    }
    /// Checks the file as the page would (size, then type from its bytes),
    /// plus request-key conflicts and pending caps, with no connection held
    /// while libmagic reads it. Stores nothing.
    fn prepare_preview<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let upload = match file(input) {
                Ok(upload) => upload,
                Err(error) => return kept(error),
            };
            let explicit_key = match request_key(input) {
                Ok(key) => key,
                Err(error) => return kept(error),
            };
            let (owner, kind, target) = match destination(input) {
                Ok(dest) => dest,
                Err(error) => return kept(error),
            };
            let target_key = match owner.target_key(scope, target) {
                Ok(key) => key,
                Err(error) => return kept(error),
            };
            let rules = match rules_on(db, scope, owner, target).await {
                Ok(rules) => rules,
                Err(error) => return kept(error),
            };
            let content_sha256 = sha256_hex(&upload.bytes);
            let stored_key = stored_request_key(explicit_key.as_deref(), &content_sha256);
            let media = &bound()?.media;
            match media
                .inspect_staged_image(
                    db,
                    scope,
                    &upload,
                    InspectRequest {
                        rules,
                        kind,
                        target_key: &target_key,
                        request_key: &stored_key,
                        content_sha256: &content_sha256,
                    },
                )
                .await
            {
                Ok(checked) => Ok(Some(json!({
                    "file_name": upload.filename,
                    "type": checked.mime_type,
                    "byte_size": upload.bytes.len(),
                    "max_bytes": rules.max_bytes,
                    "reused_asset_id": checked.reused_asset_id,
                }))),
                Err(error) => kept(refusal(error, &rules)),
            }
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.preview_prepared(client, scope, input, None)
    }
    fn preview_prepared<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (owner, kind, target) = destination(input)?;
            owner.target_key(scope, target)?;
            owner.rules(client, scope, target).await?;
            let checked = answered(prepared)?;
            let name = checked["file_name"].as_str().unwrap_or("the image");
            let mut facts = checked.clone();
            facts["summary"] = json!(format!(
                "Stage {name} as a {kind} image; then give the returned asset_id to the save"
            ));
            Ok(facts.into())
        })
    }
    fn prepares(&self) -> bool {
        true
    }
    /// Stages the image privately on Media's audited path, idempotent by
    /// `request_key` and bounded per uploader and tenant. The asset stays
    /// unservable until the destination's save claims it.
    fn prepare<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
        authority: &'a dyn bilibi_agent_api::plans::PlanAuthority,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let upload = match file(input) {
                Ok(upload) => upload,
                Err(error) => return kept(error),
            };
            let explicit_key = match request_key(input) {
                Ok(key) => key,
                Err(error) => return kept(error),
            };
            let (owner, kind, target) = match destination(input) {
                Ok(dest) => dest,
                Err(error) => return kept(error),
            };
            let target_key = match owner.target_key(scope, target) {
                Ok(key) => key,
                Err(error) => return kept(error),
            };
            let rules = match rules_on(db, scope, owner, target).await {
                Ok(rules) => rules,
                Err(error) => return kept(error),
            };
            let content_sha256 = sha256_hex(&upload.bytes);
            let stored_key = stored_request_key(explicit_key.as_deref(), &content_sha256);
            let media = &bound()?.media;
            let name = upload.filename.clone();
            let req = StageRequest {
                authority,
                owner,
                target,
                kind,
                target_key: &target_key,
                request_key: &stored_key,
                content_sha256: &content_sha256,
                rules,
            };
            match media.stage_image(db, scope, req, upload).await {
                Ok(staged) => Ok(Some(json!({
                    "asset_id": staged.asset.id,
                    "file_name": name,
                    "type": staged.asset.mime_type,
                    "byte_size": staged.asset.file_size,
                    "scan_state": staged.asset.scan_state.as_str(),
                    "expires_at": staged.expires_at,
                }))),
                Err(error) => kept(error),
            }
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        self.commit_prepared(tx, scope, input, None)
    }
    fn commit_prepared<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
        prepared: Option<&'a Value>,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (owner, kind, target) = destination(input)?;
            let target_key = owner.target_key(scope, target)?;
            owner.rules(tx.sql(), scope, target).await?;
            let stored = answered(prepared)?;
            let asset_id = stored
                .get("asset_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    bilibi_agent_api::invalid(
                        "content",
                        "was not stored; send it through plan and commit",
                    )
                })?;
            let expires_at = bound()?
                .media
                .confirm_staged_image(tx.sql(), scope, asset_id, kind, &target_key)
                .await
                .map_err(|error| match error {
                    Error::Database(error) => error.into(),
                    _ => bilibi_agent_api::invalid(
                        "content",
                        "was no longer pending; upload the image again",
                    ),
                })?;
            let mut result = stored.clone();
            result["expires_at"] = json!(expires_at);
            Ok(Output::from(result))
        })
    }
}

fn upload_schema() -> Value {
    // Read from the linked contributions, not the boot binding: the registry
    // builds schemas before services bind.
    let owners: Owners = inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == IMAGE_DESTINATIONS)
        .filter_map(|entry| Some((entry.id, entry.get::<ImageDestination>().ok()?.owner)))
        .collect();
    let kinds: Vec<&str> = owners.keys().copied().collect();
    let mut target = json!({"kind":{"type":"string","enum":kinds}});
    for owner in owners.values() {
        if let (Some(all), Some(extra)) = (
            target.as_object_mut(),
            owner.target_properties().as_object(),
        ) {
            all.extend(extra.clone());
        }
    }
    let described = owners
        .iter()
        .map(|(kind, owner)| format!("{kind}: {}", owner.describe()))
        .collect::<Vec<_>>()
        .join(" ");
    json!({"type":"object","required":["file_name","content","for"],"properties":{
        "file_name":{"type":"string","maxLength":255,"description":"The image's file name, such as logo.png"},
        "content":{"type":"string","description":"The image itself as base64, at most 8 MiB decoded; the destination's own limit is usually smaller. Its type is read from the bytes, not the name"},
        "for":{"type":"object","required":["kind"],"description":format!("Where the image will be used; its limits are that page's. {described}"),"properties":target},
        "request_key":{"type":"string","maxLength":128,"description":"Optional idempotency key (1 to 128 characters) for safe retries of the same image for the same destination; reusing the key with different bytes is refused"}
    }})
}
fn upload_output() -> Value {
    json!({"type":"object","x-plan-only":true,"description":"Never opened in a review card: use plan and commit. asset_id: staged privately and unservable until claimed by the destination's save (core.user.profile.update image_asset_id, base.public.site.set logo_asset_id, base.settings_editor.image.set asset_id) before expires_at. Also file_name, type, byte_size, scan_state and expires_at."})
}

static IMAGE_UPLOAD: ImageUpload = ImageUpload;
inventory::submit! { Contribution::new(DEFINITIONS, "base/media.images", Provenance { module: "base/media", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: UPLOAD, title: "Upload an image", summary: "Stage a profile picture, public site logo or image setting from base64 content, checked against that page's type and size limits, and get the asset_id its save claims.", keywords: &["image","upload","logo","picture","photo","avatar","media"], capability: SIGNED_IN, input: upload_schema, output: upload_output, handler: Handler::SafeWrite(&IMAGE_UPLOAD), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[],
}) }
