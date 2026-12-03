//! Reviewed account-administration operations shared by the User page and AI Connect.
use crate::{
    accounts::validate_name,
    contributions::{DELETE, UPDATE},
    identity::read_account,
    AccountError, AccountField, LinkError, UserService,
};
use bilibi_agent_api::{
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::PersonId;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub(crate) const UPDATE_ACCOUNT: &str = "core.user.account.update";
pub(crate) const REMOVE_MEMBERSHIP: &str = "core.user.membership.remove";

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate account administration operation binding".into(),
        )
    })
}

fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
    USERS.get().ok_or_else(|| Error::Internal.into())
}

fn user_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["user_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "must be a positive id"))
}

fn version(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["version"]
        .as_i64()
        .filter(|version| *version > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("version", "must be a positive version"))
}

enum Change {
    Name(String),
    Person(Option<PersonId>),
}

fn change(input: &Value) -> bilibi_agent_api::Result<Change> {
    match (input.get("name"), input.get("person_id")) {
        (Some(Value::String(name)), None) => {
            if let Some(error) = validate_name(name) {
                let mut fields = BTreeMap::new();
                fields.insert(error.field.into(), vec![error.message]);
                return Err(bilibi_agent_api::Error::InvalidInput(fields));
            }
            Ok(Change::Name(name.trim().to_owned()))
        }
        (None, Some(Value::Null)) => Ok(Change::Person(None)),
        (None, Some(value)) => value
            .as_i64()
            .and_then(|id| PersonId::new(id).ok())
            .map(|id| Change::Person(Some(id)))
            .ok_or_else(|| bilibi_agent_api::invalid("person_id", "must be a positive id or null")),
        _ => Err(bilibi_agent_api::invalid(
            "name",
            "give exactly one of name or person_id",
        )),
    }
}

fn account_error(error: AccountError) -> bilibi_agent_api::Error {
    match error {
        AccountError::Validation(errors) => {
            let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for error in errors {
                fields
                    .entry(error.field.into())
                    .or_default()
                    .push(error.message);
            }
            bilibi_agent_api::Error::InvalidInput(fields)
        }
        AccountError::NotFound => bilibi_agent_api::invalid("user_id", "is not an active member"),
        AccountError::Conflict => Error::Conflict.into(),
        AccountError::OwnAccount => {
            bilibi_agent_api::invalid("user_id", "cannot be your own account")
        }
        AccountError::Outranked | AccountError::Impersonating => {
            Error::Refused(error.to_string()).into()
        }
        AccountError::Access(error) => error.into(),
        other => Error::Refused(other.to_string()).into(),
    }
}

fn link_error(error: LinkError) -> bilibi_agent_api::Error {
    match error {
        LinkError::NotFound => bilibi_agent_api::invalid("person_id", "is not available to link"),
        LinkError::Access(error) => error.into(),
    }
}

struct Update;

async fn preview_update_on(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
    let user = user_id(input)?;
    let wanted_version = version(input)?;
    let change = change(input)?;
    let scope = users()?.fresh(sql, scope).await?;
    bilibi_authz::authorize_key(sql, &scope, UPDATE).await?;
    let account = read_account(sql, &scope, user, false)
        .await?
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "is not an active member"))?;
    if account.version != wanted_version {
        return Err(Error::Conflict.into());
    }
    if let Change::Person(Some(person)) = &change {
        bilibi_person::check_account_binding(sql, &scope, *person)
            .await
            .map_err(|error| match error {
                Error::NotFound | Error::Forbidden => {
                    bilibi_agent_api::invalid("person_id", "is not available to link")
                }
                other => other.into(),
            })?;
    }
    Ok(match change {
        Change::Name(name) => json!({"summary":format!("Rename {} to {}", account.name, name),"user_id":user,"version":wanted_version,"field":"name","name":name}),
        Change::Person(person) => json!({"summary":match person {Some(id)=>format!("Link {} to Person {}",account.name,id.get()),None=>format!("Unlink the Person from {}",account.name)},"user_id":user,"version":wanted_version,"field":"person_id","person_id":person.map(PersonId::get)}),
    }.into())
}

impl WriteHandler for Update {
    fn owner(&self) -> &'static str {
        "core/user"
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => preview_update_on(tx, scope, input).await,
                None => preview_update_on(client.sql_client().await?, scope, input).await,
            }
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let user = user_id(input)?;
            let wanted_version = version(input)?;
            match change(input)? {
                Change::Name(name) => {
                    let account = users()?
                        .update_account_in(
                            tx,
                            scope,
                            user,
                            wanted_version,
                            AccountField::Name,
                            &name,
                        )
                        .await
                        .map_err(account_error)?;
                    Ok(json!({"user_id":user,"version":account.version,"name":account.name,"path":format!("/users/{user}")}).into())
                }
                Change::Person(person) => {
                    let current = read_account(tx.sql(), scope, user, true)
                        .await?
                        .ok_or_else(|| {
                            bilibi_agent_api::invalid("user_id", "is not an active member")
                        })?;
                    if current.version != wanted_version {
                        return Err(Error::Conflict.into());
                    }
                    let links = users()?
                        .set_person_link_in(tx, scope, user, person, Some(current.links.person))
                        .await
                        .map_err(link_error)?;
                    let next = read_account(tx.sql(), scope, user, false)
                        .await?
                        .ok_or(Error::Internal)?;
                    Ok(json!({"user_id":user,"version":next.version,"person_id":links.person.map(PersonId::get),"path":format!("/users/{user}")}).into())
                }
            }
        })
    }
}

struct Remove;

async fn preview_remove_on(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
    let user = user_id(input)?;
    let scope = users()?.fresh(sql, scope).await?;
    bilibi_authz::authorize_key(sql, &scope, DELETE).await?;
    if scope.user() == user {
        return Err(bilibi_agent_api::invalid(
            "user_id",
            "cannot be your own account",
        ));
    }
    let account = read_account(sql, &scope, user, false)
        .await?
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "is not an active member"))?;
    if !bilibi_authz::holds_everything_of(sql, &scope, user).await? {
        return Err(Error::Refused("This account has permissions you do not have".into()).into());
    }
    Ok(json!({"summary":format!("Remove {} from this workspace",account.name),"user_id":user,"name":account.name,"keeps_portable_identity":true}).into())
}

impl WriteHandler for Remove {
    fn owner(&self) -> &'static str {
        "core/user"
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => preview_remove_on(tx, scope, input).await,
                None => preview_remove_on(client.sql_client().await?, scope, input).await,
            }
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let user = user_id(input)?;
            users()?
                .remove_membership_in(tx, scope, user)
                .await
                .map_err(account_error)?;
            Ok(json!({"user_id":user,"removed":true}).into())
        })
    }
}

fn update_schema() -> Value {
    json!({"type":"object","required":["user_id","version"],"properties":{
        "user_id":{"type":"integer","minimum":1},
        "version":{"type":"integer","minimum":1,"description":"Current version from the user page or a readback."},
        "name":crate::record_fields::NAME.input(json!({"maxLength":255})),
        "person_id":crate::record_fields::PERSON_ID.input(json!({"type":"integer","nullable":true,"minimum":1,"description":"A Person to link, or null to unlink."}))
    }})
}

fn remove_schema() -> Value {
    json!({"type":"object","required":["user_id"],"properties":{"user_id":{"type":"integer","minimum":1}}})
}

fn output() -> Value {
    json!({"type":"object"})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.account-administration",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions {
    operations:&[
        Operation {key:UPDATE_ACCOUNT,title:"Edit a user",summary:"Rename a workspace member, link them to a Person, or unlink that Person. Use the current account version; changing the Person ends that account's sessions.",keywords:&["user","member","name","person","link","unlink"],capability:UPDATE,input:update_schema,output,handler:Handler::SafeWrite(&Update),channels:Channels::Every,step_up:&[]},
        Operation {key:REMOVE_MEMBERSHIP,title:"Remove a member",summary:"Remove another person's membership from this workspace while keeping their portable identity and memberships elsewhere. You must hold everything they hold.",keywords:&["user","member","remove","delete","offboard"],capability:DELETE,input:remove_schema,output,handler:Handler::SafeWrite(&Remove),channels:Channels::Every,step_up:&[]},
    ],
    guides:&[Guide {key:"core.user.account_administration",title:"Managing workspace members",summary:"Rename, link or unlink, and remove workspace members through reviewed operations.",keywords:&["user","member","account","person","remove"],capability:UPDATE,body:"Use core.user.account.update with the current version to rename a member or set person_id (null unlinks). A Person link changes the account's workplace identity and ends its open sessions. Use core.user.membership.remove to remove another member only when you hold every permission they hold; it keeps their portable identity and other workspace memberships. Neither operation runs while viewing as someone else."}],
}) }
