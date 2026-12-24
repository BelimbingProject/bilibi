//! Agent/page operation for company sign-in.
use super::*;
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_module_registry::{Contribution, Provenance};
use std::sync::OnceLock;
static USERS: OnceLock<Arc<UserService>> = OnceLock::new();
pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate identity contract".into())
    })
}
fn users() -> bilibi_agent_api::Result<&'static UserService> {
    USERS.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}
struct Configure;
fn schema() -> Value {
    json!({"type":"object","required":["configuration"],"properties":{"company_id":{"type":"integer","minimum":1,"description":"Company to configure sign-in for. Omit to use your current working company."},"id":{"type":"integer"},"configuration":{"type":"string","maxLength":32768,"description":"IdentityConfiguration from core/user/sso.md. Provider secrets go only in client_secret."},"client_secret":{"type":"string","writeOnly":true,"description":"Omit to keep the current encrypted secret. Never include in a review."}}})
}
fn output() -> Value {
    json!({"type":"object","description":"Company, connection ID and public sign-in link. No secret is returned."})
}
fn parse_configuration(input: &Value) -> bilibi_agent_api::Result<IdentityConfiguration> {
    let raw = input["configuration"].as_str().ok_or_else(|| {
        bilibi_agent_api::invalid("configuration", "must be IdentityConfiguration JSON")
    })?;
    serde_json::from_str(raw).map_err(|_| {
        bilibi_agent_api::invalid("configuration", "must be valid IdentityConfiguration JSON")
    })
}
impl WriteHandler for Configure {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/companies/{id}/sso",
            "/company_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company = bilibi_agent_api::work_company_id(scope, input)?;
            bilibi_authz::authorize_proof(client, scope, config::MANAGE).await?;
            let target = users()?
                .sso_parties
                .organisation_target(
                    client,
                    scope,
                    bilibi_party_ids::OrganisationId::new(company).map_err(|_| {
                        bilibi_agent_api::invalid("company_id", "must be a positive company ID")
                    })?,
                    config::MANAGE,
                )
                .await?;
            bilibi_company::preview_writable_company(client, company, "company_id")?;
            if target.archived {
                return Err(Error::Forbidden.into());
            }
            let configuration = parse_configuration(input)?;
            Ok(json!({"company_id":company,"id":input["id"],"label":configuration.label,"enabled":configuration.enabled,"enforce_sso":configuration.enforce_sso,"creates_accounts":configuration.just_in_time,"changes_secret":input.get("client_secret").is_some_and(|v|!v.is_null())}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company = bilibi_agent_api::work_company_id(scope, input)?;
            let configuration = parse_configuration(input)?;
            let (id, public_id) = users()?
                .save_identity_configuration_in(
                    tx,
                    scope,
                    company,
                    input["id"].as_i64(),
                    configuration,
                    input["client_secret"].as_str().map(str::to_owned),
                )
                .await?;
            Ok(json!({"id":id,"public_id":public_id}).into())
        })
    }
}
inventory::submit! {Contribution::new(DEFINITIONS,"core/user.sso",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{operations:&[
 Operation{key:config::CONFIGURE,title:"Configure company sign-in",summary:"Connect a company's identity provider, choose account creation and role mapping, and keep a password administrator for emergencies.",keywords:&["sso","oidc","identity","sign-in"],capability:config::MANAGE,input:schema,output,handler:Handler::SafeWrite(&Configure),channels:Channels::Every,step_up:&[config::CONFIGURE,"base.authz.principal_role.set","base.authz.grant_all_role.assign"]},
],guides:&[]})}

pub(super) const LINK: &str = "core.user.sso.link";
pub(super) const UNLINK: &str = "core.user.sso.unlink";
struct Link {
    unlink: bool,
}
fn link_schema() -> Value {
    json!({"type":"object","required":["provider","user_id","issuer","subject"],"properties":{"provider":{"type":"string","maxLength":32},"user_id":{"type":"integer","minimum":1},"issuer":{"type":"string","maxLength":2048},"subject":{"type":"string","maxLength":255}}})
}
fn unlink_schema() -> Value {
    json!({"type":"object","required":["provider","user_id"],"properties":{"provider":{"type":"string","maxLength":32},"user_id":{"type":"integer","minimum":1}}})
}
fn link_args(input: &Value) -> bilibi_agent_api::Result<(&str, i64)> {
    let public = input["provider"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| bilibi_agent_api::invalid("provider", "must be a provider public ID"))?;
    let user = input["user_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "must be a positive user ID"))?;
    Ok((public, user))
}
impl WriteHandler for Link {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/users/{id}",
            "/user_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, config::MANAGE).await?;
            let (public, user) = link_args(input)?;
            let rows=client.query("SELECT company_id FROM user_identity_providers WHERE tenant_id=$1 AND public_id=$2",&[&scope.tenant(),&public]).await?;
            let company = rows.first().ok_or(Error::NotFound)?.get::<_, i64>(0);
            users()?
                .sso_parties
                .organisation_target(
                    client,
                    scope,
                    bilibi_party_ids::OrganisationId::new(company).map_err(|_| Error::Internal)?,
                    config::MANAGE,
                )
                .await?;
            bilibi_company::preview_writable_company(client, company, "provider")?;
            users()?
                .require_link_standing(client.sql_client().await?, scope, user, self.unlink)
                .await?;
            Ok(json!({"provider":public,"user_id":user,"unlink":self.unlink,"signs_out":self.unlink}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let (public, user) = link_args(input)?;
            if self.unlink {
                users()?
                    .unlink_external_identity_in(tx, scope, public, user)
                    .await?;
            } else {
                let issuer = input["issuer"]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        bilibi_agent_api::invalid("issuer", "must be a verified issuer string")
                    })?;
                let subject = input["subject"]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        bilibi_agent_api::invalid("subject", "must be a provider subject string")
                    })?;
                users()?
                    .link_external_identity_in(tx, scope, public, user, issuer, subject)
                    .await?;
            }
            Ok(json!({"user_id":user,"linked":!self.unlink}).into())
        })
    }
}
inventory::submit! {Contribution::new(DEFINITIONS,"core/user.sso-links",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions{operations:&[
 Operation{key:LINK,title:"Link a company identity",summary:"Link an existing company account to an exact verified issuer and provider subject. An email address alone never links an account.",keywords:&["sso","link","identity"],capability:config::MANAGE,input:link_schema,output,handler:Handler::SafeWrite(&Link{unlink:false}),channels:Channels::Every,step_up:&[config::CONFIGURE]},
 Operation{key:UNLINK,title:"Unlink a company identity",summary:"Remove another account's provider link and automatic role grants, and end its sessions. Manually assigned roles remain.",keywords:&["sso","unlink","identity"],capability:config::MANAGE,input:unlink_schema,output,handler:Handler::SafeWrite(&Link{unlink:true}),channels:Channels::Every,step_up:&[config::CONFIGURE,"base.authz.principal_role.set"]},
],guides:&[]})}
