//! JSON schemas and formatting helpers for `base/settings_editor` operator contracts.
use crate::{
    form::{Field, Plan, Step},
    operator_agent::{IMAGE_SET, SETTING_SET},
    ImagePanel, ImageSetting, COMPANY_MANAGE, GLOBAL_MANAGE,
};
use bilibi_agent_api::{invalid, Error as AgentError};
use bilibi_authz::authorize_operator;
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{ScopeKind, Settings, Target, ValueType};
use bilibi_step_up::StepUp;
use bilibi_tenancy::{PartyProofs, Scope};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};
use tokio_postgres::GenericClient;

pub(crate) struct Bound {
    pub settings: Arc<Settings>,
    pub parties: Arc<PartyProofs>,
    pub step_up: Arc<StepUp>,
    pub media: Arc<bilibi_media::Media>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub instances: Arc<bilibi_system_instance::Instances>,
    pub images: HashMap<&'static str, &'static ImageSetting>,
    pub panels: HashMap<&'static str, &'static ImagePanel>,
}

pub(crate) fn parse_target(input: &Value) -> bilibi_agent_api::Result<Target> {
    let scope_name = match input.get("scope").and_then(Value::as_str) {
        Some("") | None => "global",
        Some(other) => other,
    };
    let company_id = input.get("company_id").and_then(Value::as_i64);
    match scope_name {
        "global" => {
            if company_id.is_some() {
                return Err(invalid(
                    "company_id",
                    "company_id is only allowed when scope is 'company'",
                ));
            }
            Ok(Target::Global)
        }
        "tenant" => {
            if company_id.is_some() {
                return Err(invalid(
                    "company_id",
                    "company_id is only allowed when scope is 'company'",
                ));
            }
            Ok(Target::Tenant)
        }
        "company" => {
            let Some(id) = company_id else {
                return Err(invalid(
                    "company_id",
                    "company_id is required when scope is 'company'",
                ));
            };
            let org = OrganisationId::new(id)
                .map_err(|_| invalid("company_id", "must be a positive company ID"))?;
            Ok(Target::Company(org))
        }
        _ => Err(invalid("scope", "must be 'global', 'tenant', or 'company'")),
    }
}

pub(crate) fn scope_label(target: Target) -> (&'static str, Option<i64>) {
    match target {
        Target::Global => ("global", None),
        Target::Tenant => ("tenant", None),
        Target::Company(id) => ("company", Some(id.get())),
        Target::User { company } => ("user", company.map(|id| id.get())),
    }
}

pub(crate) fn source_label(source: Option<ScopeKind>) -> &'static str {
    match source {
        Some(ScopeKind::Global) => "global",
        Some(ScopeKind::Tenant) => "tenant",
        Some(ScopeKind::Company) => "company",
        Some(ScopeKind::User) => "user",
        None => "default",
    }
}

fn value_type_label(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::Array => "array_or_object",
        ValueType::Boolean => "boolean",
        ValueType::Float => "float",
        ValueType::Integer => "integer",
        ValueType::Mixed => "mixed",
        ValueType::String => "string",
    }
}

pub(crate) async fn authorize_target(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
) -> bilibi_agent_api::Result<()> {
    authorize_operator(client, scope, GLOBAL_MANAGE).await?;
    if let Target::Company(id) = target {
        bound
            .parties
            .organisation_target(client, scope, id, COMPANY_MANAGE)
            .await?;
        bound.parties.organisation(client, scope, id).await?;
    }
    Ok(())
}

pub(crate) async fn plan_for_target(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
) -> bilibi_agent_api::Result<Plan> {
    authorize_target(bound, client, scope, target).await?;
    crate::form::plan(
        client,
        &bound.settings,
        scope,
        target,
        crate::form::Mode::Operator,
        &HashMap::new(),
    )
    .await
    .map_err(Into::into)
}

pub(crate) async fn require_setting_step_up(
    bound: &Bound,
    scope: &Scope,
    key: &str,
) -> bilibi_agent_api::Result<()> {
    let Some(guard) = bound.step_up.guarding_setting(key) else {
        return Ok(());
    };
    bound
        .step_up
        .require(scope, guard.operation.key, &format!("setting:{key}"))
        .await
        .map_err(Into::into)
}

pub(crate) fn setting_json(bound: &Bound, field: &Field) -> Value {
    let is_image = bound.images.contains_key(field.key);
    let write_via = if field.encrypted() {
        "browser_only"
    } else if is_image {
        IMAGE_SET
    } else {
        SETTING_SET
    };
    json!({
        "key": field.key,
        "module": field.module,
        "area": field.editor.group,
        "label": field.editor.label,
        "help": field.editor.help,
        "value_type": value_type_label(field.definition.value_type),
        "nullable": field.definition.nullable,
        "encrypted": field.encrypted(),
        "has_stored_value": field.encrypted() && field.stored_secret,
        "revealable": field.revealable(),
        "image": is_image,
        "write_via": write_via,
        "value": if field.encrypted() { Value::Null } else { field.value.clone() },
        "overridden": field.overridden,
        "install_seeded": field.install_seeded,
        "source": source_label(field.source),
        "step_up_operation": bound.step_up.guarding_setting(field.key).map(|guard| guard.operation.key),
    })
}

pub(crate) enum ImageOwner {
    Panel {
        key: &'static str,
        panel: &'static ImagePanel,
    },
    Setting {
        image: &'static ImageSetting,
        field: Field,
    },
}
impl ImageOwner {
    pub fn key(&self) -> &'static str {
        match self {
            Self::Panel { key, .. } => key,
            Self::Setting { field, .. } => field.key,
        }
    }
    pub fn directory(&self) -> &'static str {
        match self {
            Self::Panel { panel, .. } => panel.image.directory,
            Self::Setting { image, .. } => image.directory,
        }
    }
    pub fn max_bytes(&self) -> u64 {
        match self {
            Self::Panel { panel, .. } => panel.image.max_bytes,
            Self::Setting { image, .. } => image.max_bytes,
        }
    }
}

pub(crate) async fn authorize_image(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
    key: &str,
) -> bilibi_agent_api::Result<ImageOwner> {
    if let Some((&panel_key, &panel)) = bound.panels.get_key_value(key) {
        if !matches!(target, Target::Global) {
            return Err(invalid(
                "scope",
                "Image panel settings only apply globally.",
            ));
        }
        authorize_operator(client, scope, panel.capability).await?;
        return Ok(ImageOwner::Panel {
            key: panel_key,
            panel,
        });
    }
    let Some(&image) = bound.images.get(key) else {
        return Err(AgentError::NotFound);
    };
    let plan = plan_for_target(bound, client, scope, target).await?;
    let field = plan.field(key).cloned().ok_or(AgentError::NotFound)?;
    Ok(ImageOwner::Setting { image, field })
}

pub(crate) fn image_target_key(target: Target, key: &str) -> String {
    let (scope_name, company_id) = scope_label(target);
    format!("{scope_name}:{}:{key}", company_id.unwrap_or(0))
}

pub(crate) fn setting_image_claim<'a>(
    target_key: &'a str,
    owner: &ImageOwner,
) -> bilibi_media::ImageClaim<'a> {
    bilibi_media::ImageClaim {
        kind: "setting",
        target_key,
        rules: bilibi_media::ImageRules {
            directory: owner.directory(),
            max_bytes: owner.max_bytes(),
            types: bilibi_media::ImageTypes::Raster,
        },
    }
}

fn image_asset_refused() -> bilibi_agent_api::Error {
    invalid(
        "asset_id",
        "must be a PNG, JPEG or WebP image within the allowed size limit",
    )
}

pub(crate) async fn check_image_asset(
    bound: &Bound,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    claim: bilibi_media::ImageClaim<'_>,
    asset_id: i64,
) -> bilibi_agent_api::Result<()> {
    match bound
        .media
        .check_image(client, scope, asset_id, claim)
        .await
    {
        Ok(()) => Ok(()),
        Err(bilibi_media::Error::Database(error)) => Err(error.into()),
        Err(_) => Err(image_asset_refused()),
    }
}

pub(crate) async fn claim_image_asset(
    bound: &Bound,
    tx: &mut bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    claim: bilibi_media::ImageClaim<'_>,
    asset_id: i64,
    previous_asset_id: Option<i64>,
) -> bilibi_agent_api::Result<()> {
    match bound
        .media
        .claim_image(tx, scope, asset_id, claim, previous_asset_id)
        .await
    {
        Ok(()) => Ok(()),
        Err(bilibi_media::Error::Database(error)) => Err(error.into()),
        Err(_) => Err(image_asset_refused()),
    }
}

pub(crate) async fn release_image_asset(
    bound: &Bound,
    tx: &mut bilibi_database::MutationTransaction<'_>,
    scope: &Scope,
    target_key: &str,
    previous_asset_id: Option<i64>,
) -> bilibi_agent_api::Result<()> {
    bound
        .media
        .release_image(tx, scope, "setting", target_key, previous_asset_id)
        .await
        .map_err(|error| match error {
            bilibi_media::Error::Database(error) => error.into(),
            _ => bilibi_database::Error::Internal.into(),
        })
}

pub(crate) fn parse_restore_keys(input: &Value) -> bilibi_agent_api::Result<Option<Vec<String>>> {
    let Some(items) = input.get("keys").and_then(Value::as_array) else {
        return Ok(None);
    };
    if items.len() > 500 {
        return Err(invalid("keys", "must contain at most 500 keys"));
    }
    Ok(Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    ))
}

pub(crate) fn require_non_image_field<'a>(
    bound: &Bound,
    plan: &'a Plan,
    key: &str,
    image_msg: &'static str,
) -> bilibi_agent_api::Result<&'a Field> {
    if bound.images.contains_key(key) {
        return Err(invalid("key", image_msg));
    }
    plan.field(key).ok_or(AgentError::NotFound)
}

pub(crate) fn parse_decision(
    field: &Field,
    input: &Value,
) -> bilibi_agent_api::Result<(&'static str, Step)> {
    let raw = input
        .get("value")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("value", "must be a string"))?;
    let step = if raw.is_empty() {
        if field.overridden {
            Step::Clear
        } else {
            Step::Skip
        }
    } else {
        crate::form::decide(field, raw).map_err(|message| invalid("value", message))?
    };
    let name = match &step {
        Step::Skip => "unchanged",
        Step::Clear => "cleared",
        Step::Write(_) => "saved",
    };
    Ok((name, step))
}

pub(crate) fn list_schema() -> Value {
    let mut props = scope_properties();
    props.insert(
        "area".into(),
        json!({ "type": "string", "maxLength": 80, "description": "Filter by settings area." }),
    );
    props.insert(
        "module".into(),
        json!({ "type": "string", "maxLength": 80, "description": "Filter by owning module." }),
    );
    props.insert(
        "search".into(),
        json!({ "type": "string", "maxLength": 120, "description": "Case-insensitive search across key, label, help, and area." }),
    );
    props.insert(
        "overridden_only".into(),
        json!({ "type": "boolean", "description": "Only return settings explicitly overridden at the chosen scope." }),
    );
    json!({ "type": "object", "properties": props, "additionalProperties": false })
}

pub(crate) fn set_schema() -> Value {
    let mut props = scope_properties();
    props.insert(
        "key".into(),
        json!({ "type": "string", "maxLength": 160, "description": "Setting key from base.settings_editor.setting.list." }),
    );
    props.insert(
        "value".into(),
        json!({ "type": "string", "maxLength": 1048576, "description": "New value as text ('true'/'false' for booleans, decimal/integer for numbers, JSON for arrays/objects, empty to clear)." }),
    );
    json!({
        "type": "object",
        "required": ["key", "value"],
        "properties": props,
        "additionalProperties": false
    })
}

pub(crate) fn key_schema() -> Value {
    let mut props = scope_properties();
    props.insert(
        "key".into(),
        json!({ "type": "string", "maxLength": 160, "description": "Setting key." }),
    );
    json!({
        "type": "object",
        "required": ["key"],
        "properties": props,
        "additionalProperties": false
    })
}

pub(crate) fn restore_schema() -> Value {
    let mut props = scope_properties();
    props.insert(
        "keys".into(),
        json!({
            "type": "array",
            "items": { "type": "string", "maxLength": 160 },
            "description": "Optional list of overridden keys to restore (up to 500); omit to restore all overridden settings in this scope. Install-seeded global settings are preserved."
        }),
    );
    json!({ "type": "object", "properties": props, "additionalProperties": false })
}

pub(crate) fn image_set_schema() -> Value {
    let mut props = scope_properties();
    props.insert(
        "key".into(),
        json!({ "type": "string", "maxLength": 160, "description": "Image setting key or panel setting key." }),
    );
    props.insert(
        "asset_id".into(),
        json!({ "type": "integer", "minimum": 1, "description": "Uploaded Media raster asset ID: store one with base.media.image.upload for setting, with this key and scope." }),
    );
    json!({
        "type": "object",
        "required": ["key", "asset_id"],
        "properties": props,
        "additionalProperties": false
    })
}

pub(crate) fn object_output() -> Value {
    json!({ "type": "object" })
}

fn scope_properties() -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "scope".into(),
        json!({
            "type": "string",
            "enum": ["global", "tenant", "company"],
            "description": "Target settings scope (defaults to 'global')."
        }),
    );
    map.insert(
        "company_id".into(),
        json!({
            "type": "integer",
            "minimum": 1,
            "description": "Required when scope is 'company'."
        }),
    );
    map
}
