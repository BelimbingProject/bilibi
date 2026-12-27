//! Operator settings and image operation contracts for `base/settings_editor`.
//! Secret plaintext values are excluded: reads keep encrypted values masked
//! and `setting.set` refuses encrypted settings so plaintext secrets stay in a
//! direct human browser flow (`save_secret_setting`).
use crate::{
    form::{Field, Step},
    operator_schemas::{
        authorize_image, check_image_asset, claim_image_asset, image_set_schema, image_target_key,
        key_schema, list_schema, object_output, parse_decision, parse_restore_keys, parse_target,
        plan_for_target, release_image_asset, require_non_image_field, require_setting_step_up,
        restore_schema, scope_label, set_schema, setting_image_claim, setting_json, Bound,
        ImageOwner,
    },
    ImagePanel, ImageSetting, GLOBAL_MANAGE,
};
use bilibi_agent_api::{
    invalid, json::Output, text_field, Channels, Definitions, Error as AgentError, Guide, Handler,
    Operation, OperationClient, OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Settings, Target};
use bilibi_step_up::StepUp;
use bilibi_tenancy::{PartyProofs, Scope};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};
use tokio_postgres::GenericClient;

pub const SETTING_LIST: &str = "base.settings_editor.setting.list";
pub const SETTING_SET: &str = "base.settings_editor.setting.set";
pub const SETTING_CLEAR: &str = "base.settings_editor.setting.clear";
pub const SETTINGS_RESTORE: &str = "base.settings_editor.settings.restore";
pub const IMAGE_SET: &str = "base.settings_editor.image.set";
pub const IMAGE_REMOVE: &str = "base.settings_editor.image.remove";

const INSTALL_SEEDED_CLEAR_REFUSED: &str =
    "Installation settings cannot be cleared, so set a new value directly instead.";

static BOUND: OnceLock<Bound> = OnceLock::new();

pub(crate) fn bind(
    settings: Arc<Settings>,
    parties: Arc<PartyProofs>,
    step_up: Arc<StepUp>,
    media: Arc<bilibi_media::Media>,
    locales: Arc<bilibi_locale::Locales>,
    instances: Arc<bilibi_system_instance::Instances>,
    images: HashMap<&'static str, &'static ImageSetting>,
    panels: HashMap<&'static str, &'static ImagePanel>,
) -> bool {
    BOUND
        .set(Bound {
            settings,
            parties,
            step_up,
            media,
            locales,
            instances,
            images,
            panels,
        })
        .is_ok()
}

fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}

pub(crate) fn scope_input(target: Target, mut fields: Value) -> Value {
    if let Some(obj) = fields.as_object_mut() {
        match target {
            Target::Global => {
                obj.insert("scope".into(), json!("global"));
            }
            Target::Tenant => {
                obj.insert("scope".into(), json!("tenant"));
            }
            Target::Company(id) => {
                obj.insert("scope".into(), json!("company"));
                obj.insert("company_id".into(), json!(id.get()));
            }
            Target::User { .. } => {}
        }
    }
    fields
}

pub(crate) fn map_page_error(error: AgentError) -> Error {
    const DEFAULT_REFUSED: &str = "The value was refused; nothing was changed.";
    match error {
        AgentError::Backend(error) => error,
        AgentError::Forbidden => Error::Forbidden,
        AgentError::NotFound => Error::NotFound,
        AgentError::InvalidInput(fields) => {
            let message = fields
                .values()
                .flatten()
                .next()
                .cloned()
                .unwrap_or_else(|| DEFAULT_REFUSED.into());
            Error::refused(message)
        }
        AgentError::PlanRejected(results) => {
            let rejected = results
                .as_array()
                .and_then(|rows| rows.iter().find_map(|row| row.get("error")));
            match rejected.and_then(|error| error["code"].as_str()) {
                Some("missing_capability") => Error::Forbidden,
                Some("not_found") => Error::NotFound,
                Some("invalid_input") => {
                    let message = rejected
                        .and_then(|error| error["fields"].as_object())
                        .and_then(|fields| {
                            fields
                                .values()
                                .filter_map(Value::as_array)
                                .flatten()
                                .find_map(Value::as_str)
                        })
                        .map(str::to_owned)
                        .unwrap_or_else(|| DEFAULT_REFUSED.into());
                    Error::refused(message)
                }
                Some("rejected")
                    if rejected.is_some_and(|error| error["reason"] == "record_changed") =>
                {
                    Error::Conflict
                }
                _ => Error::Internal,
            }
        }
        _ => Error::Internal,
    }
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "base/settings_editor"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = bound()?;
            let client = client.sql_client().await?;
            let target = parse_target(input)?;
            let plan = plan_for_target(bound, client, scope, target).await?;
            let area = text_field(input, "area");
            let module = text_field(input, "module");
            let search = text_field(input, "search").to_lowercase();
            let overridden_only = input
                .get("overridden_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let (scope_name, company_id) = scope_label(target);
            let mut settings: Vec<Value> = plan
                .fields
                .iter()
                .filter(|field| area.is_empty() || field.editor.group == area)
                .filter(|field| module.is_empty() || field.module == module)
                .filter(|field| !overridden_only || field.overridden)
                .filter(|field| {
                    search.is_empty()
                        || field.key.to_lowercase().contains(&search)
                        || field.editor.label.to_lowercase().contains(&search)
                        || field.editor.help.to_lowercase().contains(&search)
                        || field.editor.group.to_lowercase().contains(&search)
                })
                .map(|field| setting_json(bound, field))
                .collect();
            settings.sort_by(|a, b| {
                a["key"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["key"].as_str().unwrap_or(""))
            });
            Ok(json!({
                "scope": scope_name,
                "company_id": company_id,
                "encryption_available": bound.settings.encryption_available(),
                "settings": settings,
            })
            .into())
        })
    }
}

enum Write {
    Set,
    Clear,
    Restore,
    ImageSet,
    ImageRemove,
}

impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "base/settings_editor"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/system/settings"))
    }
    fn scrub_input(&self, input: &mut Value) {
        if matches!(self, Self::Set) {
            crate::agent::scrub_secret_value(bound().ok().map(|b| b.settings.as_ref()), input);
        }
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = bound()?;
            let facts = if let Some(tx) = client.transaction() {
                preview(self, bound, tx, scope, input).await?
            } else {
                let sql = client.sql_client().await?;
                preview(self, bound, sql, scope, input).await?
            };
            Ok(Output::from(facts))
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let bound = bound()?;
            let facts = commit(self, bound, tx, scope, input).await?;
            Ok(Output::from(facts))
        })
    }
}

async fn inherited_value(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
    field: &Field,
) -> bilibi_agent_api::Result<Value> {
    if field.encrypted() {
        return Ok(Value::Null);
    }
    let parent = match target {
        Target::Global => return Ok((field.definition.default)()),
        Target::Tenant => Target::Global,
        Target::Company(_) => Target::Tenant,
        Target::User { .. } => return Err(bilibi_agent_api::Error::Backend(Error::Invalid)),
    };
    let mut values = bound
        .settings
        .resolve_masked(client, scope, parent, &[field.key])
        .await?;
    Ok(values.remove(field.key).ok_or(Error::Internal)?.value)
}

async fn preview(
    kind: &Write,
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let target = parse_target(input)?;
    let (scope_name, company_id) = scope_label(target);
    match kind {
        Write::Set => {
            let key = text_field(input, "key");
            let plan = plan_for_target(bound, client, scope, target).await?;
            let field = require_non_image_field(
                bound,
                &plan,
                &key,
                "Use base.settings_editor.image.set for image settings.",
            )?;
            if field.encrypted() {
                return Err(invalid(
                    "key",
                    "Secret settings must be changed directly in the browser.",
                ));
            }
            let (action, step) = parse_decision(field, input)?;
            if matches!(step, Step::Clear)
                && matches!(target, Target::Global)
                && field.install_seeded
            {
                return Err(invalid("value", INSTALL_SEEDED_CLEAR_REFUSED));
            }
            if let Step::Write(ref value) = step {
                crate::system_settings::preview_set(bound, client, scope, target, field.key, value)
                    .await?;
            }
            let after = match step {
                Step::Skip => field.value.clone(),
                Step::Clear => inherited_value(bound, client, scope, target, field).await?,
                Step::Write(value) => value,
            };
            Ok(json!({
                "key": field.key,
                "scope": scope_name,
                "company_id": company_id,
                "action": action,
                "before_value": field.value,
                "after_value": after,
                "step_up_required": action != "unchanged" && bound.step_up.guarding_setting(field.key).is_some(),
            }))
        }
        Write::Clear => {
            let key = text_field(input, "key");
            let plan = plan_for_target(bound, client, scope, target).await?;
            let field = require_non_image_field(
                bound,
                &plan,
                &key,
                "Use base.settings_editor.image.remove for image settings.",
            )?;
            if matches!(target, Target::Global) && field.install_seeded {
                return Err(invalid("key", INSTALL_SEEDED_CLEAR_REFUSED));
            }
            Ok(json!({
                "key": field.key,
                "scope": scope_name,
                "company_id": company_id,
                "overridden": field.overridden,
                "encrypted": field.encrypted(),
                "before_value": field.value,
                "after_value": if field.overridden { inherited_value(bound, client, scope, target, field).await? } else { field.value.clone() },
                "step_up_required": field.overridden && bound.step_up.guarding_setting(field.key).is_some(),
            }))
        }
        Write::Restore => {
            let plan = plan_for_target(bound, client, scope, target).await?;
            let filter = parse_restore_keys(input)?;
            let matches_filter = |field: &&Field| {
                filter
                    .as_ref()
                    .is_none_or(|wanted| wanted.iter().any(|k| k == field.key))
            };
            let keys: Vec<&str> = plan
                .fields
                .iter()
                .filter(|field| field.restorable(target))
                .filter(matches_filter)
                .map(|field| field.key)
                .collect();
            let preserved: Vec<&str> = plan
                .fields
                .iter()
                .filter(|field| field.overridden && !field.restorable(target))
                .filter(matches_filter)
                .map(|field| field.key)
                .collect();
            Ok(json!({
                "scope": scope_name,
                "company_id": company_id,
                "count": keys.len(),
                "keys": keys,
                "preserved": preserved,
                "requires_step_up": keys.iter().any(|key| bound.step_up.guarding_setting(key).is_some()),
            }))
        }
        Write::ImageSet => {
            let key = text_field(input, "key");
            let asset_id = input
                .get("asset_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("asset_id", "must be a positive asset ID"))?;
            let owner = authorize_image(bound, client, scope, target, &key).await?;
            let target_key = image_target_key(target, owner.key());
            check_image_asset(
                bound,
                client,
                scope,
                setting_image_claim(&target_key, &owner),
                asset_id,
            )
            .await?;
            let before_asset_id = match &owner {
                ImageOwner::Panel { key, .. } => {
                    bound.settings.get_global(client, key).await?.as_i64()
                }
                ImageOwner::Setting { field, .. } => field.value.as_i64(),
            };
            Ok(json!({
                "key": owner.key(),
                "scope": scope_name,
                "company_id": company_id,
                "before_asset_id": before_asset_id,
                "asset_id": asset_id,
                "step_up_required": matches!(&owner, ImageOwner::Setting { field, .. } if bound.step_up.guarding_setting(field.key).is_some()),
            }))
        }
        Write::ImageRemove => {
            let key = text_field(input, "key");
            let owner = authorize_image(bound, client, scope, target, &key).await?;
            let before_asset_id = match &owner {
                ImageOwner::Panel { key, .. } => {
                    bound.settings.get_global(client, key).await?.as_i64()
                }
                ImageOwner::Setting { field, .. } => field.value.as_i64(),
            };
            Ok(json!({
                "key": owner.key(),
                "scope": scope_name,
                "company_id": company_id,
                "before_asset_id": before_asset_id,
                "step_up_required": matches!(&owner, ImageOwner::Setting { field, .. } if bound.step_up.guarding_setting(field.key).is_some()),
            }))
        }
    }
}

async fn commit(
    kind: &Write,
    bound: &Bound,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let target = parse_target(input)?;
    let (scope_name, company_id) = scope_label(target);
    match kind {
        Write::Set => {
            let key = text_field(input, "key");
            let plan = plan_for_target(bound, tx.sql(), scope, target).await?;
            let field = require_non_image_field(
                bound,
                &plan,
                &key,
                "Use base.settings_editor.image.set for image settings.",
            )?
            .clone();
            if field.encrypted() {
                return Err(invalid(
                    "key",
                    "Secret settings must be changed directly in the browser.",
                ));
            }
            let (step_name, step) = parse_decision(&field, input)?;
            if matches!(step, Step::Clear)
                && matches!(target, Target::Global)
                && field.install_seeded
            {
                return Err(invalid("value", INSTALL_SEEDED_CLEAR_REFUSED));
            }
            match step {
                Step::Skip => {}
                Step::Clear => {
                    crate::system_settings::clear_setting(
                        bound, tx, scope, target, field.key, true,
                    )
                    .await?;
                }
                Step::Write(value) => {
                    crate::system_settings::put_setting(bound, tx, scope, target, field.key, value)
                        .await?;
                }
            }
            Ok(json!({
                "key": field.key,
                "scope": scope_name,
                "company_id": company_id,
                "step": step_name,
                "changed": step_name != "unchanged",
            }))
        }
        Write::Clear => {
            let key = text_field(input, "key");
            let plan = plan_for_target(bound, tx.sql(), scope, target).await?;
            let field = require_non_image_field(
                bound,
                &plan,
                &key,
                "Use base.settings_editor.image.remove for image settings.",
            )?
            .clone();
            if matches!(target, Target::Global) && field.install_seeded {
                return Err(invalid("key", INSTALL_SEEDED_CLEAR_REFUSED));
            }
            if !field.overridden {
                return Ok(json!({
                    "key": field.key,
                    "scope": scope_name,
                    "company_id": company_id,
                    "step": "unchanged",
                    "changed": false,
                }));
            }
            crate::system_settings::clear_setting(bound, tx, scope, target, field.key, true)
                .await?;
            Ok(json!({
                "key": field.key,
                "scope": scope_name,
                "company_id": company_id,
                "step": "cleared",
                "changed": true,
            }))
        }
        Write::Restore => {
            // Asked now, not read off the page: a save since the dialog opened may
            // already have cleared one, and a revoked field is no longer shown.
            let plan = plan_for_target(bound, tx.sql(), scope, target).await?;
            let filter = parse_restore_keys(input)?;
            let matches_filter = |field: &Field| {
                filter
                    .as_ref()
                    .is_none_or(|wanted| wanted.iter().any(|k| k == field.key))
            };
            let mut fields = Vec::new();
            let mut preserved = Vec::new();
            for field in plan.fields {
                if !field.overridden || !matches_filter(&field) {
                    continue;
                }
                if field.restorable(target) {
                    fields.push(field);
                } else {
                    preserved.push(field.key);
                }
            }
            for field in &fields {
                require_setting_step_up(bound, scope, field.key).await?;
            }
            let mut restored = Vec::with_capacity(fields.len());
            for field in &fields {
                let previous = field.value.as_i64().filter(|id| *id > 0);
                crate::system_settings::clear_setting(bound, tx, scope, target, field.key, false)
                    .await?;
                if bound.images.contains_key(field.key) {
                    let target_key = image_target_key(target, field.key);
                    release_image_asset(bound, tx, scope, &target_key, previous).await?;
                }
                restored.push(field.key);
            }
            Ok(json!({
                "scope": scope_name,
                "company_id": company_id,
                "restored": restored.len(),
                "keys": restored,
                "preserved": preserved,
            }))
        }
        Write::ImageSet => {
            let key = text_field(input, "key");
            let asset_id = input
                .get("asset_id")
                .and_then(Value::as_i64)
                .filter(|id| *id > 0)
                .ok_or_else(|| invalid("asset_id", "must be a positive asset ID"))?;
            let owner = authorize_image(bound, tx.sql(), scope, target, &key).await?;
            let target_key = image_target_key(target, owner.key());
            let claim = setting_image_claim(&target_key, &owner);
            check_image_asset(bound, tx.sql(), scope, claim, asset_id).await?;
            if let ImageOwner::Setting { field, .. } = &owner {
                require_setting_step_up(bound, scope, field.key).await?;
            }
            let previous = match &owner {
                ImageOwner::Panel { key, .. } => {
                    bound.settings.get_global(tx.sql(), key).await?.as_i64()
                }
                ImageOwner::Setting { field, .. } => field.value.as_i64(),
            }
            .filter(|id| *id > 0);
            bound
                .settings
                .put(tx, scope, target, owner.key(), json!(asset_id))
                .await?;
            claim_image_asset(bound, tx, scope, claim, asset_id, previous).await?;
            Ok(json!({
                "key": owner.key(),
                "scope": scope_name,
                "company_id": company_id,
                "asset_id": asset_id,
            }))
        }
        Write::ImageRemove => {
            let key = text_field(input, "key");
            let owner = authorize_image(bound, tx.sql(), scope, target, &key).await?;
            if let ImageOwner::Setting { field, .. } = &owner {
                require_setting_step_up(bound, scope, field.key).await?;
            }
            let previous = match &owner {
                ImageOwner::Panel { key, .. } => {
                    bound.settings.get_global(tx.sql(), key).await?.as_i64()
                }
                ImageOwner::Setting { field, .. } => field.value.as_i64(),
            }
            .filter(|id| *id > 0);
            bound
                .settings
                .delete(tx, scope, target, owner.key())
                .await?;
            let target_key = image_target_key(target, owner.key());
            release_image_asset(bound, tx, scope, &target_key, previous).await?;
            Ok(json!({
                "key": owner.key(),
                "scope": scope_name,
                "company_id": company_id,
                "removed": true,
            }))
        }
    }
}

static LIST: List = List;
static SET: Write = Write::Set;
static CLEAR: Write = Write::Clear;
static RESTORE: Write = Write::Restore;
static IMAGE_SET_HANDLER: Write = Write::ImageSet;
static IMAGE_REMOVE_HANDLER: Write = Write::ImageRemove;

inventory::submit! { Contribution::new(DEFINITIONS, "base/settings_editor.operator", Provenance { module: "base/settings_editor", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation {
            key: SETTING_LIST,
            title: "List operator settings",
            summary: "Inspect global, tenant-default, or company settings this operator may manage. Encrypted secret values are never returned.",
            keywords: &["settings", "system settings", "global", "company", "operator"],
            capability: SIGNED_IN,
            input: list_schema,
            output: object_output,
            handler: Handler::Read(&LIST),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: SETTING_SET,
            title: "Save an operator setting",
            summary: "Review and save one non-secret setting at global, tenant, or company scope (or clear it with an empty string). Secret settings are refused and must be set directly in the browser.",
            keywords: &["settings", "save", "set", "global", "company", "operator"],
            capability: GLOBAL_MANAGE,
            input: set_schema,
            output: object_output,
            handler: Handler::SafeWrite(&SET),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: SETTING_CLEAR,
            title: "Clear one operator setting override",
            summary: "Remove an explicit override for one setting so it inherits from its parent scope or default again (allowed for secrets as well, without handling plaintext).",
            keywords: &["settings", "clear", "reset", "override", "operator"],
            capability: GLOBAL_MANAGE,
            input: key_schema,
            output: object_output,
            handler: Handler::SafeWrite(&CLEAR),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: SETTINGS_RESTORE,
            title: "Restore operator settings to defaults",
            summary: "Restore changed settings to defaults while keeping installation settings.",
            keywords: &["settings", "restore", "defaults", "reset", "operator"],
            capability: GLOBAL_MANAGE,
            input: restore_schema,
            output: object_output,
            handler: Handler::SafeWrite(&RESTORE),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: IMAGE_SET,
            title: "Set an image setting or brand panel image",
            summary: "Attach a validated Media raster asset ID to a System Settings image setting or a Global ImagePanel setting.",
            keywords: &["settings", "image", "logo", "panel", "media"],
            capability: SIGNED_IN,
            input: image_set_schema,
            output: object_output,
            handler: Handler::SafeWrite(&IMAGE_SET_HANDLER),
            channels: Channels::Every,
            step_up: &[],
        },
        Operation {
            key: IMAGE_REMOVE,
            title: "Remove an image setting or brand panel image",
            summary: "Clear a System Settings image setting or a Global ImagePanel setting override.",
            keywords: &["settings", "image", "remove", "clear", "logo", "panel"],
            capability: SIGNED_IN,
            input: key_schema,
            output: object_output,
            handler: Handler::SafeWrite(&IMAGE_REMOVE_HANDLER),
            channels: Channels::Every,
            step_up: &[],
        },
    ],
    guides: &[Guide {
        key: "base.settings_editor.operator",
        title: "System Settings and image panels (operator)",
        summary: "Read, set, clear, or restore global, tenant-default, and company settings or image settings.",
        keywords: &["settings", "system settings", "global", "company", "image", "secret"],
        capability: GLOBAL_MANAGE,
        body: "Call base.settings_editor.setting.list with scope='global', 'tenant', or 'company' (+ company_id) to see editable settings, their current values, and whether any requires Base Step-up. Encrypted secret settings never return plaintext and cannot be set via base.settings_editor.setting.set: ask a human operator to enter the secret directly on /system/settings (you may still clear an override with base.settings_editor.setting.clear). Use base.settings_editor.setting.set for non-secret settings, base.settings_editor.settings.restore to restore overrides, and base.settings_editor.image.set/.remove for Media-backed image settings and panels.",
    }],
}) }

/// Image settings and panels for `base.media.image.upload`: `for` names the
/// setting's `key`, and `scope` and `company_id` as `image.set` takes them,
/// so the upload is authorized and limited as that setting's save is.
struct SettingImage;
impl bilibi_media::ImageOwner for SettingImage {
    fn describe(&self) -> &'static str {
        "an image setting or brand panel image; also give key, and scope and company_id as base.settings_editor.image.set takes them, then save it with that operation's asset_id."
    }
    fn target_properties(&self) -> Value {
        let mut properties = crate::operator_schemas::image_set_schema()["properties"].clone();
        if let Some(properties) = properties.as_object_mut() {
            properties.remove("asset_id");
        }
        properties
    }
    fn target_key(&self, _scope: &Scope, target: &Value) -> bilibi_agent_api::Result<String> {
        let settings_target = parse_target(target)?;
        let key = text_field(target, "key");
        Ok(image_target_key(settings_target, &key))
    }
    fn rules<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        target: &'a Value,
    ) -> bilibi_media::RulesFuture<'a> {
        Box::pin(async move {
            let bound = bound()?;
            let settings_target = parse_target(target)?;
            let key = text_field(target, "key");
            let owner = authorize_image(
                bound,
                client.sql_client().await?,
                scope,
                settings_target,
                &key,
            )
            .await?;
            Ok(bilibi_media::ImageRules {
                directory: owner.directory(),
                max_bytes: owner.max_bytes(),
                types: bilibi_media::ImageTypes::Raster,
            })
        })
    }
    fn referenced_assets<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        tenant: i64,
        asset_ids: &'a [i64],
    ) -> bilibi_media::ReferencedFuture<'a> {
        Box::pin(async move {
            if asset_ids.is_empty() {
                return Ok(Vec::new());
            }
            let bound = bound().map_err(|_| Error::Internal)?;
            let mut keys: Vec<&str> = bound
                .images
                .keys()
                .chain(bound.panels.keys())
                .copied()
                .collect();
            keys.sort_unstable();
            keys.dedup();
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let sql = client.sql_client().await?;
            let rows = sql
                .query(
                    "SELECT DISTINCT asset_id FROM ( \
                         SELECT CASE \
                             WHEN jsonb_typeof(value) = 'number' AND value::text ~ '^[1-9][0-9]{0,18}$' \
                             THEN (value::text)::bigint \
                         END AS asset_id \
                         FROM base_settings \
                         WHERE key = ANY($1) \
                           AND NOT is_encrypted \
                           AND ((scope_type = 'global' AND tenant_id = 0) \
                                OR (scope_type IN ('tenant', 'company') AND tenant_id = $2)) \
                     ) s \
                     WHERE asset_id = ANY($3)",
                    &[&keys, &tenant, &asset_ids],
                )
                .await?;
            Ok(rows.into_iter().map(|row| row.get(0)).collect())
        })
    }
}
static SETTING_IMAGE: SettingImage = SettingImage;
inventory::submit! { Contribution::new(bilibi_media::IMAGE_DESTINATIONS, "setting", Provenance { module: "base/settings_editor", source: file!(), line: line!() }, &bilibi_media::ImageDestination { owner: &SETTING_IMAGE }) }
