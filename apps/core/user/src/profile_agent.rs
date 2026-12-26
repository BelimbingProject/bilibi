//! Reviewed self-profile operation shared by My settings and AI Connect.
use crate::{
    accounts::{email_taken, profile_fields, profile_version},
    identity::read_account,
    AccountError, UserService,
};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, ReadHandler,
    WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub(crate) const READ: &str = "core.user.profile.read";
pub(crate) const UPDATE: &str = "core.user.profile.update";
pub(crate) const REMOVE_IMAGE: &str = "core.user.profile.remove_image";
pub(crate) const SEND_VERIFICATION: &str = "core.user.profile.send_verification";

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate profile operation binding".into())
    })
}

fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
    USERS.get().ok_or_else(|| Error::Internal.into())
}

fn version(input: &Value) -> bilibi_agent_api::Result<&str> {
    input["version"].as_str().ok_or_else(|| {
        bilibi_agent_api::invalid("version", "use the version from core.user.profile.read")
    })
}

fn fields(input: &Value) -> (&str, &str) {
    (
        input["name"].as_str().unwrap_or_default(),
        input["email"].as_str().unwrap_or_default(),
    )
}

/// The picture an update names, if any.
fn image_asset_id(input: &Value) -> bilibi_agent_api::Result<Option<i64>> {
    match input.get("image_asset_id") {
        None | Some(Value::Null) => Ok(None),
        Some(id) => id.as_i64().filter(|id| *id > 0).map(Some).ok_or_else(|| {
            bilibi_agent_api::invalid("image_asset_id", "must be a positive asset id")
        }),
    }
}
fn image_refused() -> bilibi_agent_api::Error {
    bilibi_agent_api::invalid(
        "image_asset_id",
        format!(
            "must be a readable PNG, JPEG or WebP image of this workspace of at most {} bytes; store one with base.media.image.upload for profile_image",
            crate::PROFILE_IMAGE_MAX_BYTES
        ),
    )
}

fn account_error(error: AccountError) -> bilibi_agent_api::Error {
    match error {
        AccountError::Validation(errors) => {
            let mut fields = BTreeMap::new();
            for error in errors {
                fields
                    .entry(error.field.into())
                    .or_insert_with(Vec::new)
                    .push(error.message);
            }
            bilibi_agent_api::Error::InvalidInput(fields)
        }
        AccountError::Conflict => Error::Conflict.into(),
        AccountError::Access(error) => error.into(),
        other => Error::Refused(other.to_string()).into(),
    }
}

async fn current(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
) -> bilibi_agent_api::Result<crate::Account> {
    read_account(client, scope, scope.user(), false)
        .await?
        .ok_or(Error::Unauthorized.into())
}

struct Read;
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            let account = current(sql, scope).await?;
            let can_confirm = !account.email_verified
                && account.company_sign_in.is_none()
                && users()?.verification_configured()
                && match users()?
                    .sessions
                    .require_portable_authority(sql, scope)
                    .await
                {
                    Ok(()) => true,
                    Err(Error::Forbidden) => false,
                    Err(error) => return Err(error.into()),
                };
            Ok(json!({"name":account.name,"email":account.email,"email_verified":account.email_verified,"can_confirm":can_confirm,"version":profile_version(scope, &account)}).into())
        })
    }
}

struct Update;
async fn preview_update_on(
    sql: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
    let (name, email) = fields(input);
    let (name, email) = profile_fields(name, email)
        .map_err(|errors| account_error(AccountError::Validation(errors)))?;
    let account = current(sql, scope).await?;
    let current_version = profile_version(scope, &account);
    if current_version != version(input)? {
        return Err(bilibi_agent_api::record_changed(current_version));
    }
    let image = image_asset_id(input)?;
    if let Some(id) = image {
        if !users()?.check_profile_image(sql, scope, id).await? {
            return Err(image_refused());
        }
    }
    let email_changed = account.email != email;
    if email_changed {
        crate::accounts::validate_new_address(&email).map_err(account_error)?;
        users()?
            .sessions
            .require_portable_authority(sql, scope)
            .await?;
        if email_taken(sql, &email, Some(scope.user())).await? {
            return Err(bilibi_agent_api::invalid("email", "has already been taken"));
        }
    }
    Ok(json!({"summary":"Update my profile details","name":name,"email":email,"email_changed":email_changed,"version":current_version,"image_asset_id":image,"credential_ownership_proof":if email_changed {"portable browser session"} else {"not required"}}).into())
}

impl WriteHandler for Update {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/settings/profile"))
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let tx = client.transaction().ok_or(Error::Internal)?;
            preview_update_on(tx, scope, input).await
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (name, email) = fields(input);
            let image = image_asset_id(input)?;
            let outcome = users()?
                .update_profile_in(tx, scope, Some(version(input)?), name, email)
                .await
                .map_err(account_error)?;
            if let Some(id) = image {
                if !users()?.set_profile_image_in(tx, scope, id).await? {
                    return Err(image_refused());
                }
            }
            let account = current(tx.sql(), scope).await?;
            Ok(json!({"name":account.name,"email":account.email,"version":profile_version(scope, &account),"email_changed":outcome.email_changed,"confirmation_queued":outcome.confirmation_queued,"path":"/settings/profile"}).into())
        })
    }
}

fn verification_error(error: crate::CredentialError) -> bilibi_agent_api::Error {
    match error {
        crate::CredentialError::AlreadyVerified => {
            Error::Refused("This email address is already confirmed.".into()).into()
        }
        crate::CredentialError::VerificationUnavailable => {
            Error::Refused("Ask your administrator to set up email confirmation.".into()).into()
        }
        crate::CredentialError::Other(error) => error.into(),
        _ => Error::Internal.into(),
    }
}

struct SendVerification;
impl WriteHandler for SendVerification {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/settings/profile"))
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            users()?
                .preview_verification(client.transaction().ok_or(Error::Internal)?, scope)
                .await
                .map_err(verification_error)?;
            Ok(json!({"summary":"Send a confirmation link for my sign-in email"}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            if !users()?
                .queue_email_verification(tx, scope)
                .await
                .map_err(verification_error)?
            {
                return Err(crate::verification::wait_to_resend().into());
            }
            Ok(json!({"path":"/settings/profile"}).into())
        })
    }
}

struct RemoveImage;
impl WriteHandler for RemoveImage {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/settings/profile"))
    }
    fn audit_as_operation(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        _scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async { Ok(json!({"summary":"Remove my profile picture"}).into()) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            users()?.remove_profile_image_in(tx, scope).await?;
            Ok(json!({"path":"/settings/profile"}).into())
        })
    }
}

fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn update_schema() -> Value {
    json!({"type":"object","required":["version","name","email"],"properties":{"version":{"type":"string","maxLength":64},"name":{"type":"string"},"email":{"type":"string"},"image_asset_id":{"type":"integer","minimum":1,"description":"Set your profile picture: the asset_id base.media.image.upload returned for profile_image. Leave it out to keep the picture"}}})
}
fn output() -> Value {
    json!({"type":"object"})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.profile",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{
    operations:&[
        Operation{key:READ,title:"Read my profile",summary:"Read your name, sign-in email and current version before editing your profile.",keywords:&["profile","name","email","me"],capability:SIGNED_IN,input:empty_schema,output,handler:Handler::Read(&Read),channels:Channels::Every,step_up:&[]},
        Operation{key:UPDATE,title:"Update my profile",summary:"Change your name, portable sign-in email or profile picture. An email change requires the portable browser credential that owns the shared identity.",keywords:&["profile","name","email","picture","me"],capability:SIGNED_IN,input:update_schema,output,handler:Handler::SafeWrite(&Update),channels:Channels::Every,step_up:&[]},
        Operation{key:REMOVE_IMAGE,title:"Remove my profile picture",summary:"Clear your profile picture and show your initials.",keywords:&["profile","picture","image"],capability:SIGNED_IN,input:empty_schema,output,handler:Handler::SafeWrite(&RemoveImage),channels:Channels::Every,step_up:&[]},
        Operation{key:SEND_VERIFICATION,title:"Send my confirmation link",summary:"Request a one-hour confirmation link from Profile in your own browser session.",keywords:&["profile","email","verify","confirm"],capability:SIGNED_IN,input:empty_schema,output,handler:Handler::SafeWrite(&SendVerification),channels:Channels::Every,step_up:&[]},
    ],guides:&[],
})}

/// Profile pictures for `base.media.image.upload`: the signed-in account's
/// own, stored as the My settings page stores it.
struct ProfileImage;
impl bilibi_media::ImageOwner for ProfileImage {
    fn describe(&self) -> &'static str {
        "your own profile picture; save it with core.user.profile.update image_asset_id."
    }
    fn target_key(&self, scope: &Scope, _target: &Value) -> bilibi_agent_api::Result<String> {
        Ok(format!("user:{}", scope.user()))
    }
    fn rules<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _target: &'a Value,
    ) -> bilibi_media::RulesFuture<'a> {
        Box::pin(async move {
            current(client.sql_client().await?, scope).await?;
            Ok(bilibi_media::ImageRules {
                directory: crate::PROFILE_IMAGE_DIRECTORY,
                max_bytes: crate::PROFILE_IMAGE_MAX_BYTES,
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
            let sql = client.sql_client().await?;
            let rows = sql
                .query(
                    "SELECT DISTINCT asset_id FROM ( \
                         SELECT CASE \
                             WHEN jsonb_typeof(value) = 'number' AND value::text ~ '^[1-9][0-9]{0,18}$' \
                             THEN (value::text)::bigint \
                         END AS asset_id \
                         FROM base_settings \
                         WHERE key = $1 AND scope_type = 'user' AND tenant_id = $2 AND NOT is_encrypted \
                     ) s \
                     WHERE asset_id = ANY($3)",
                    &[&crate::PROFILE_IMAGE_KEY, &tenant, &asset_ids],
                )
                .await?;
            Ok(rows.into_iter().map(|row| row.get(0)).collect())
        })
    }
}
static PROFILE_IMAGE: ProfileImage = ProfileImage;
inventory::submit! { Contribution::new(bilibi_media::IMAGE_DESTINATIONS, "profile_image", Provenance { module: "core/user", source: file!(), line: line!() }, &bilibi_media::ImageDestination { owner: &PROFILE_IMAGE }) }
