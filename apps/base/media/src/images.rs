//! Public image destinations and the AI Connect upload that stores an image
//! for one of them (`base.media.image.upload`). A module whose save takes a
//! Media asset id for an image (a profile picture, a public site logo, an
//! image setting) contributes an `ImageDestination` under the name an agent
//! gives as `for.kind`. Its owner checks the caller may change that image
//! and says how the page stores it (directory, size limit, types), so the
//! upload keeps the page's limits without Media depending on the owner.
use crate::{Error, Media, Upload};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bilibi_agent_api::{
    json::Output, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    PrepareFuture, WriteHandler, DEFINITIONS, INLINE_FILE_BYTES, SIGNED_IN,
};
use bilibi_database::{Db, MutationTransaction};
use bilibi_module_registry::{
    Catalog, Consumer, Contribution, Entry, Module, Provenance, RegistryError,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};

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

/// The module that owns a destination's save.
pub trait ImageOwner: Send + Sync {
    /// One line for the agent: which image this is and what else `for`
    /// names (a setting's `key`, say).
    fn describe(&self) -> &'static str;
    /// JSON Schema properties `for` takes besides `kind`; none by default.
    fn target_properties(&self) -> Value {
        json!({})
    }
    /// Checks, as the save does, that the caller may change this image now,
    /// and says how it is stored. `target` is the operation's `for` object.
    fn rules<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        target: &'a Value,
    ) -> RulesFuture<'a>;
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

/// The destination `for.kind` names, with its `for` object.
fn destination(input: &Value) -> bilibi_agent_api::Result<(&'static dyn ImageOwner, &Value)> {
    let target = &input["for"];
    let kind = target["kind"].as_str().unwrap_or_default();
    let owners = &bound()?.owners;
    let owner = owners.get(kind).copied().ok_or_else(|| {
        let kinds = owners.keys().copied().collect::<Vec<_>>().join(", ");
        bilibi_agent_api::invalid("for.kind", format!("must be one of: {kinds}"))
    })?;
    Ok((owner, target))
}

/// The decoded file the input carries.
fn file(input: &Value) -> bilibi_agent_api::Result<Upload> {
    let filename = input["file_name"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| bilibi_agent_api::invalid("file_name", "is needed with content"))?;
    let content = input["content"]
        .as_str()
        .ok_or_else(|| bilibi_agent_api::invalid("content", "is needed: the image as base64"))?;
    let bytes = STANDARD
        .decode(content)
        .map_err(|_| bilibi_agent_api::invalid("content", "is not valid base64"))?;
    if bytes.len() > INLINE_FILE_BYTES {
        return Err(bilibi_agent_api::invalid(
            "content",
            format!("must be at most 8 MiB ({INLINE_FILE_BYTES} bytes) decoded"),
        ));
    }
    Ok(Upload {
        filename: filename.to_owned(),
        bytes,
    })
}

/// A refusal of the file in the words the agent can act on; other failures
/// keep their shared meaning.
fn refusal(error: Error, rules: &ImageRules) -> bilibi_agent_api::Error {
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
        Error::Database(error) => error.into(),
        Error::ScanningRequired => bilibi_agent_api::invalid("content", error.to_string()),
        _ => bilibi_agent_api::invalid(
            "content",
            "could not be stored; ask an administrator to check the media settings",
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
    input: &Value,
) -> bilibi_agent_api::Result<ImageRules> {
    let (owner, target) = destination(input)?;
    let client = db.get().await.map_err(bilibi_database::Error::from)?;
    owner.rules(&**client, scope, target).await
}

struct ImageUpload;
impl WriteHandler for ImageUpload {
    fn owner(&self) -> &'static str {
        "base/media"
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
    /// with no connection held while libmagic reads it. Stores nothing.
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
            let rules = match rules_on(db, scope, input).await {
                Ok(rules) => rules,
                Err(error) => return kept(error),
            };
            let media = &bound()?.media;
            match media.inspect_public_image(db, &upload, &rules).await {
                Ok(mime_type) => Ok(Some(json!({
                    "file_name": upload.filename,
                    "type": mime_type,
                    "byte_size": upload.bytes.len(),
                    "max_bytes": rules.max_bytes,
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
            let (owner, target) = destination(input)?;
            owner.rules(client, scope, target).await?;
            let checked = answered(prepared)?;
            let kind = target["kind"].as_str().unwrap_or_default();
            let name = checked["file_name"].as_str().unwrap_or("the image");
            let mut facts = checked.clone();
            facts["summary"] = json!(format!(
                "Store {name} as a {kind} image; then give the returned asset_id to the save"
            ));
            Ok(facts.into())
        })
    }
    fn prepares(&self) -> bool {
        true
    }
    /// Stores the image the way its page does, on Media's own transaction,
    /// so the malware scan and the audit row are the page's too.
    fn prepare<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
        _authority: &'a dyn bilibi_agent_api::plans::PlanAuthority,
    ) -> PrepareFuture<'a> {
        Box::pin(async move {
            let upload = match file(input) {
                Ok(upload) => upload,
                Err(error) => return kept(error),
            };
            let rules = match rules_on(db, scope, input).await {
                Ok(rules) => rules,
                Err(error) => return kept(error),
            };
            let media = &bound()?.media;
            let name = upload.filename.clone();
            match media.put_public_image_as(db, scope, upload, &rules).await {
                Ok(asset) => Ok(Some(json!({
                    "asset_id": asset.id,
                    "file_name": name,
                    "type": asset.mime_type,
                    "byte_size": asset.file_size,
                    "scan_state": asset.scan_state.as_str(),
                }))),
                Err(error) => kept(refusal(error, &rules)),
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
            let (owner, target) = destination(input)?;
            owner.rules(tx.sql(), scope, target).await?;
            let stored = answered(prepared)?;
            if stored.get("asset_id").is_none() {
                return Err(bilibi_agent_api::invalid(
                    "content",
                    "was not stored; send it through plan and commit",
                ));
            }
            Ok(Output::from(stored.clone()))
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
        "for":{"type":"object","required":["kind"],"description":format!("Where the image will be used; its limits are that page's. {described}"),"properties":target}
    }})
}
fn upload_output() -> Value {
    json!({"type":"object","x-plan-only":true,"description":"Never opened in a review card: use plan and commit. asset_id: give it to the destination's save (core.user.profile.update image_asset_id, base.public.site.set logo_asset_id, base.settings_editor.image.set asset_id). Also file_name, type, byte_size and scan_state: a file still pending its malware scan is accepted by a save once it is scanned clean."})
}

static IMAGE_UPLOAD: ImageUpload = ImageUpload;
inventory::submit! { Contribution::new(DEFINITIONS, "base/media.images", Provenance { module: "base/media", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: UPLOAD, title: "Upload an image", summary: "Store a profile picture, public site logo or image setting from base64 content, checked against that page's type and size limits, and get the asset_id its save takes.", keywords: &["image","upload","logo","picture","photo","avatar","media"], capability: SIGNED_IN, input: upload_schema, output: upload_output, handler: Handler::SafeWrite(&IMAGE_UPLOAD), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[],
}) }
