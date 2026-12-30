//! Reviewed account-administration operations shared by the User page and AI Connect.
use crate::{
    accounts::{reject_impersonation, validate_name},
    contributions::{DELETE, LIST, UPDATE, VIEW},
    identity::read_account,
    AccountError, AccountField, LinkError, UserService,
};
use bilibi_agent_api::{
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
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
pub(crate) const LINK_SELF: &str = "link_self";
pub(crate) const UNLINK_SELF: &str = "unlink_self";
const ACCOUNT_TARGET_RESERVED: &str = "core/user.account_target";

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();

pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate account administration operation binding".into(),
        )
    })
}

pub(crate) fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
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
        AccountError::Outranked => bilibi_agent_api::invalid("user_id", error.to_string()),
        AccountError::Impersonating => Error::Refused(error.to_string()).into(),
        AccountError::Access(error) => error.into(),
        other => Error::Refused(other.to_string()).into(),
    }
}

pub(crate) fn link_error(error: LinkError) -> bilibi_agent_api::Error {
    match error {
        LinkError::NotFound => bilibi_agent_api::invalid("person_id", "is not available to link"),
        LinkError::Access(error) => error.into(),
    }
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
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let user = user_id(input)?;
            let account = match client.transaction() {
                Some(tx) => users()?.account_on(tx, scope, user).await?,
                None => {
                    users()?
                        .account_on(client.sql_client().await?, scope, user)
                        .await?
                }
            };
            Ok(json!({"user_id":user,"version":account.version}).into())
        })
    }
}

struct List;

impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "core/user"
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let search = input["search"]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty());
            let page = input["page"].as_i64().unwrap_or(1);
            let page_size = input["page_size"].as_i64().unwrap_or(50);
            let (accounts, total) = if let Some(tx) = client.transaction() {
                let scope = users()?.fresh(tx, scope).await?;
                crate::identity::list_accounts_on(tx, &scope, search, page, page_size).await?
            } else {
                let sql = client.sql_client().await?;
                let scope = users()?.fresh(sql, scope).await?;
                crate::identity::list_accounts_on(sql, &scope, search, page, page_size).await?
            };
            let entries: Vec<_> = accounts
                .iter()
                .map(|account| {
                    json!({
                        "user_id": account.id,
                        "name": account.name,
                        "email": account.email,
                        "person_id": account.links.person.map(PersonId::get),
                    })
                })
                .collect();
            Ok(
                json!({"entries": entries, "total": total, "page": page, "page_size": page_size})
                    .into(),
            )
        })
    }
}

async fn visible_name(
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    name: String,
) -> bilibi_agent_api::Result<Option<String>> {
    match bilibi_authz::authorize_key(sql, scope, VIEW).await {
        Ok(()) => Ok(Some(name)),
        Err(Error::Forbidden) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn reject_self_binding(scope: &Scope, user: i64) -> bilibi_agent_api::Result<()> {
    if scope.user() == user {
        return Err(bilibi_agent_api::invalid(
            "person_id",
            "Change the Person for your own account on the Users or Contacts page in Bilibi.",
        ));
    }
    Ok(())
}

fn repeated_member() -> bilibi_agent_api::Error {
    bilibi_agent_api::invalid(
        "user_id",
        "is already changed by an earlier step of this plan",
    )
}

fn check_member_unreserved(
    client: &dyn OperationClient,
    user: i64,
) -> bilibi_agent_api::Result<()> {
    if client.preview_value_reserved(ACCOUNT_TARGET_RESERVED, &user.to_string()) {
        return Err(repeated_member());
    }
    Ok(())
}

fn reserve_member_locks(
    client: &dyn OperationClient,
    tenant: i64,
    user: i64,
    lock_credentials: bool,
    person: Option<PersonId>,
) -> bilibi_agent_api::Result<()> {
    if !client.reserve_preview_value(ACCOUNT_TARGET_RESERVED, &user.to_string()) {
        return Err(repeated_member());
    }
    if lock_credentials {
        client.reserve_account_credentials(tenant, user);
    }
    if let Some(person) = person {
        client.reserve_plan_lock(
            "core/user",
            "3_person".into(),
            person.get(),
            Box::new(|tx, scope, id| {
                Box::pin(async move {
                    let person = PersonId::new(id).map_err(|_| Error::Invalid)?;
                    bilibi_person::lock_for_account_binding_on(tx, scope, person)
                        .await
                        .map_err(|error| match error {
                            Error::NotFound => {
                                bilibi_agent_api::invalid("person_id", "is not available to link")
                            }
                            other => other.into(),
                        })
                })
            }),
        );
    }
    client.reserve_plan_lock(
        "core/user",
        "4_user".into(),
        user,
        Box::new(|tx, scope, user| {
            Box::pin(async move {
                read_account(tx, scope, user, true).await?.ok_or_else(|| {
                    bilibi_agent_api::invalid("user_id", "is not an active member")
                })?;
                Ok(())
            })
        }),
    );
    Ok(())
}

struct Update;

async fn preview_update_on(
    client: &dyn OperationClient,
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
    let user = user_id(input)?;
    let wanted_version = version(input)?;
    let change = change(input)?;
    let scope = users()?.fresh(sql, scope).await?;
    reject_impersonation(&scope).map_err(account_error)?;
    bilibi_authz::authorize_key(sql, &scope, UPDATE).await?;
    if matches!(&change, Change::Person(Some(_))) {
        crate::identity::authorize_person_link(sql, &scope).await?;
    }
    if matches!(&change, Change::Person(_)) {
        reject_self_binding(&scope, user)?;
    }
    check_member_unreserved(client, user)?;
    let account = read_account(sql, &scope, user, false)
        .await?
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "is not an active member"))?;
    if bilibi_authz::holds_owner_authority(sql, &scope, user).await? {
        return Err(bilibi_agent_api::invalid(
            "user_id",
            AccountError::Outranked.to_string(),
        ));
    }
    if account.version != wanted_version {
        return Err(bilibi_agent_api::record_changed(account.version));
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
    let (lock_credentials, reserved_person) = match &change {
        Change::Name(_) => (false, None),
        Change::Person(person) => (true, *person),
    };
    reserve_member_locks(
        client,
        scope.tenant(),
        user,
        lock_credentials,
        reserved_person,
    )?;
    let label = visible_name(sql, &scope, account.name)
        .await?
        .unwrap_or_else(|| format!("member {user}"));
    let preview = match change {
        Change::Name(name) => {
            json!({"summary":format!("Rename {label} to {name}"),"user_id":user,"version":wanted_version,"field":"name","name":name})
        }
        Change::Person(person) => {
            let (summary, person_link) = match person {
                Some(id) => (
                    format!("Link {label} to Person {}", id.get()),
                    format!("Link to Person {}", id.get()),
                ),
                None => (
                    format!("Unlink the Person from {label}"),
                    "Unlink Person".into(),
                ),
            };
            json!({
                "summary": summary,
                "user_id": user,
                "version": wanted_version,
                "field": "person_id",
                "person_id": person.map(PersonId::get),
                "person_link": person_link,
            })
        }
    };
    Ok(preview.into())
}

impl WriteHandler for Update {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/users/{id}",
            "/user_id",
        ))
    }

    fn audit_as_operation(&self) -> bool {
        true
    }

    fn requires_homogeneous_plan(&self) -> bool {
        true
    }

    fn plan_companions(&self) -> &'static [&'static str] {
        &[REMOVE_MEMBERSHIP]
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => preview_update_on(client, tx, scope, input).await,
                None => preview_update_on(client, client.sql_client().await?, scope, input).await,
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
                    reject_self_binding(scope, user)?;
                    let (links, version) = users()?
                        .set_person_link_in(tx, scope, user, person, Some(wanted_version))
                        .await
                        .map_err(link_error)?;
                    Ok(json!({"user_id":user,"version":version,"person_id":links.person.map(PersonId::get),"path":format!("/users/{user}")}).into())
                }
            }
        })
    }
}

struct Remove;

async fn preview_remove_on(
    client: &dyn OperationClient,
    sql: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
    let user = user_id(input)?;
    let scope = users()?.fresh(sql, scope).await?;
    reject_impersonation(&scope).map_err(account_error)?;
    bilibi_authz::authorize_key(sql, &scope, DELETE).await?;
    if scope.user() == user {
        return Err(bilibi_agent_api::invalid(
            "user_id",
            "cannot be your own account",
        ));
    }
    check_member_unreserved(client, user)?;
    let account = read_account(sql, &scope, user, false)
        .await?
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "is not an active member"))?;
    if !bilibi_authz::holds_everything_of(sql, &scope, user).await? {
        return Err(bilibi_agent_api::invalid(
            "user_id",
            AccountError::Outranked.to_string(),
        ));
    }
    reserve_member_locks(client, scope.tenant(), user, true, None)?;
    let workplaces = crate::desks::staffed_workplaces(sql, &scope, &[user]).await?;
    for affected in crate::desks::staffing_accounts(sql, &scope, &workplaces, &[]).await? {
        client.reserve_account_credentials(scope.tenant(), affected);
    }
    let name = visible_name(sql, &scope, account.name).await?;
    let label = name.clone().unwrap_or_else(|| format!("member {user}"));
    let mut preview = json!({"summary":format!("Remove {label} from this workspace"),"user_id":user,"keeps_portable_identity":true});
    if let Some(name) = name {
        preview["name"] = json!(name);
    }
    Ok(preview.into())
}

impl WriteHandler for Remove {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/users"))
    }

    fn audit_as_operation(&self) -> bool {
        true
    }

    fn requires_homogeneous_plan(&self) -> bool {
        true
    }

    fn plan_companions(&self) -> &'static [&'static str] {
        &[UPDATE_ACCOUNT]
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => preview_remove_on(client, tx, scope, input).await,
                None => preview_remove_on(client, client.sql_client().await?, scope, input).await,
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
        "version":{"type":"integer","minimum":1,"description":"Current version from core.user.account.read or the user page."},
        "name":crate::record_fields::NAME.input(json!({"maxLength":255})),
        "person_id":crate::record_fields::PERSON_ID.input(json!({"type":"integer","nullable":true,"minimum":1,"description":"A Person to link, or null to unlink."}))
    }})
}

fn user_schema() -> Value {
    json!({"type":"object","required":["user_id"],"properties":{"user_id":{"type":"integer","minimum":1}}})
}

fn list_schema() -> Value {
    json!({"type":"object","properties":{
        "search":{"type":"string","maxLength":255,"description":"Part of a member's name or sign-in email."},
        "page":{"type":"integer","minimum":1,"maximum":1000000},
        "page_size":{"type":"integer","minimum":1,"maximum":100,"default":50}
    }})
}

fn list_output() -> Value {
    json!({"type":"object","description":"One page of staff accounts: user_id, name, email and linked person_id (null when unlinked), with total, page and page_size."})
}

fn output() -> Value {
    json!({"type":"object"})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.account-administration",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions {
    operations:&[
        Operation {key:"core.user.account.list",title:"List member accounts",summary:"Search active staff accounts by name or sign-in email and read their user_id, name, email and linked person_id.",keywords:&["user","member","account","staff","list","email","person", "who can sign in", "find a colleague"],capability:LIST,input:list_schema,output:list_output,handler:Handler::Read(&List),channels:Channels::Every,step_up:&[]},
        Operation {key:"core.user.account.read",title:"Read a member's account version",summary:"Read the current version of a workspace member for editing their name or Person link.",keywords:&["user","member","account","version"],capability:VIEW,input:user_schema,output,handler:Handler::Read(&Read),channels:Channels::Every,step_up:&[]},
        Operation {key:UPDATE_ACCOUNT,title:"Edit a user",summary:"Rename a workspace member, link them to a Person, or unlink that Person. Use the current account version. Change your own Person link in the browser.",keywords:&["user","member","name","person","link","unlink"],capability:UPDATE,input:update_schema,output,handler:Handler::SafeWrite(&Update),channels:Channels::Every,step_up:&[]},
        Operation {key:REMOVE_MEMBERSHIP,title:"Remove a member",summary:"Remove another person's membership from this workspace while keeping their portable identity and memberships elsewhere. You must hold everything they hold.",keywords:&["user","member","remove","delete","offboard", "someone left the company", "take away access"],capability:DELETE,input:user_schema,output,handler:Handler::SafeWrite(&Remove),channels:Channels::Every,step_up:&[]},
    ],
    guides:&[Guide {key:"core.user.account_administration",title:"Managing workspace members",summary:"Rename, link or unlink, and remove workspace members through reviewed operations.",keywords:&["user","member","account","person","remove"],capability:UPDATE,body:"Use core.user.account.list to find a staff account and its linked Person (name, email, user_id, person_id) and core.user.account.read for one account's current version. Use core.user.account.update with that version to rename a member or set person_id (null unlinks). A Person link changes the account's workplace identity and ends its open sessions. Change the Person for your own account in the browser. Keep account changes and membership removals in a separate plan from other operations. Use core.user.membership.remove to remove another member only when you hold every permission they hold; it keeps their portable identity and other workspace memberships. Neither operation runs while viewing as someone else."}],
}) }
