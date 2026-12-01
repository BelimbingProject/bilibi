//! The portal operations agents may call
//! (`core.portal.*`): thin adapters over the `PortalService` facade
//! with the sealed scope the registry proved. Reads return the portal's
//! options and the invitations; every write is a reviewed safe write whose preview shares
//! the facade's checks without writing and whose commit writes through the
//! plan's audited transaction. The staff page calls the same contracts. Same
//! shape as `core/currency`.
use crate::{
    facade::{Checked, FieldError, InvitationInput, OptionsInput, PortalService},
    MANAGE, VIEW,
};
use bilibi_agent_api::{
    json::{Data, Output, Page},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::{AffiliationId, PersonId};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub const OPTIONS_GET: &str = "core.portal.options.get";
pub const OPTIONS_SET: &str = "core.portal.options.set";
pub const LIST: &str = "core.portal.invitation.list";
pub const INVITE: &str = "core.portal.invitation.create";
pub const REVOKE: &str = "core.portal.invitation.revoke";
pub const ACCOUNTS: &str = "core.portal.account.list";
pub const ACCOUNT_REVOKE: &str = "core.portal.account.revoke";
pub const ACCOUNT_RESTORE: &str = "core.portal.account.restore";
pub const ROLES: &str = "core.portal.role.list";
pub const ACCOUNT_ROLE_GRANT: &str = "core.portal.account.role.grant";
pub const ACCOUNT_ROLE_REVOKE: &str = "core.portal.account.role.revoke";
pub const REGISTRATIONS: &str = "core.portal.registration.list";
pub const APPROVE: &str = "core.portal.registration.approve";
pub const REJECT: &str = "core.portal.registration.reject";

static BOUND: OnceLock<Arc<PortalService>> = OnceLock::new();
pub(crate) fn bind(access: Arc<PortalService>) -> bilibi_module_registry::Result<()> {
    BOUND.set(access).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate portal agent binding".into())
    })
}
fn access() -> bilibi_agent_api::Result<&'static PortalService> {
    BOUND.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}
fn checked<T>(checked: Checked<T>) -> bilibi_agent_api::Result<T> {
    checked.map_err(|errors: Vec<FieldError>| {
        let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for error in errors {
            fields
                .entry(error.field.to_owned())
                .or_default()
                .push(error.message);
        }
        bilibi_agent_api::Error::InvalidInput(fields)
    })
}
fn found(error: Error) -> bilibi_agent_api::Error {
    match error {
        Error::NotFound => bilibi_agent_api::Error::NotFound,
        other => other.into(),
    }
}
fn options_input(input: &Value) -> OptionsInput {
    OptionsInput {
        registration: input["registration"].as_bool().unwrap_or(false),
        version: input["version"].as_i64(),
    }
}
fn invitation_input(input: &Value) -> bilibi_agent_api::Result<InvitationInput> {
    let person = input["person_id"]
        .as_i64()
        .and_then(|id| PersonId::new(id).ok())
        .ok_or(Error::Invalid)?;
    let affiliation = match input["affiliation_id"].as_i64() {
        None => None,
        Some(id) => Some(AffiliationId::new(id).map_err(|_| Error::Invalid)?),
    };
    Ok(InvitationInput {
        person,
        affiliation,
        name: bilibi_agent_api::text_field(input, "name"),
        email: bilibi_agent_api::text_field(input, "email"),
    })
}
/// The Person (and affiliation) an approval invites.
fn chosen(input: &Value) -> bilibi_agent_api::Result<(PersonId, Option<AffiliationId>)> {
    let person = input["person_id"]
        .as_i64()
        .and_then(|id| PersonId::new(id).ok())
        .ok_or(Error::Invalid)?;
    let affiliation = match input["affiliation_id"].as_i64() {
        None => None,
        Some(id) => Some(AffiliationId::new(id).map_err(|_| Error::Invalid)?),
    };
    Ok((person, affiliation))
}
fn id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(Error::Invalid.into())
}
fn role_code(input: &Value) -> bilibi_agent_api::Result<String> {
    let code = bilibi_agent_api::text_field(input, "role");
    if code.trim().is_empty() || code.len() > 200 {
        return Err(Error::Invalid.into());
    }
    Ok(code)
}

enum Read {
    Site,
    List,
    Accounts,
    Roles,
    Registrations,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "core/portal"
    }
    fn call<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let access = access()?;
            let client = _client.sql_client().await?;
            match self {
                Self::Site => {
                    let site = access.site(client, scope).await.map_err(found)?;
                    Ok(Output::Data(Data::Json(json!({
                        "site": site.map(|site| site.to_json()),
                    }))))
                }
                Self::Registrations => {
                    let page = input["page"].as_i64().unwrap_or(1).max(1);
                    let size = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
                    let (entries, total) = access
                        .registrations(client, scope, page, size)
                        .await
                        .map_err(found)?;
                    Ok(Output::Page(Page {
                        entries: Data::Json(json!(entries
                            .iter()
                            .map(|registration| registration.to_json())
                            .collect::<Vec<_>>())),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    }))
                }
                Self::Accounts => {
                    let page = input["page"].as_i64().unwrap_or(1).max(1);
                    let size = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
                    let (entries, total) = access
                        .accounts(client, scope, page, size)
                        .await
                        .map_err(found)?;
                    let ids: Vec<i64> = entries.iter().map(|account| account.id).collect();
                    let roles = access
                        .account_roles(client, scope, &ids)
                        .await
                        .map_err(found)?;
                    Ok(Output::Page(Page {
                        entries: Data::Json(json!(entries
                            .iter()
                            .map(|account| account_with_roles_json(
                                account,
                                roles.get(&account.id).map(Vec::as_slice).unwrap_or(&[])
                            ))
                            .collect::<Vec<_>>())),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    }))
                }
                Self::Roles => {
                    let items = access.portal_roles(client, scope).await.map_err(found)?;
                    Ok(Output::Data(Data::Json(json!({ "items": items }))))
                }
                Self::List => {
                    let page = input["page"].as_i64().unwrap_or(1).max(1);
                    let size = input["page_size"].as_i64().unwrap_or(25).clamp(1, 100);
                    let (entries, total) = access
                        .invitations(client, scope, page, size)
                        .await
                        .map_err(found)?;
                    Ok(Output::Page(Page {
                        entries: Data::Json(json!(entries
                            .iter()
                            .map(|invitation| invitation.to_json())
                            .collect::<Vec<_>>())),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    }))
                }
            }
        })
    }
}

enum Write {
    Site,
    Invite,
    Revoke,
    /// Revoke (`false`) or restore (`true`) a customer's portal access.
    Access(bool),
    /// Give (`true`) or remove (`false`) an extra contributed portal role.
    AccountRole(bool),
    Approve,
    Reject,
}
impl Write {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let access = access()?;
        let value = match self {
            Self::Site => {
                let (before, after) = checked(
                    access
                        .preview_options(client, scope, &options_input(input))
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": if after.registration {
                        format!("Let people ask for an account on the {} portal; each request waits for approval", after.title)
                    } else {
                        format!("Stop taking requests for an account on the {} portal", after.title)
                    },
                    "before": before.map(|site| site.to_json()),
                    "after": after.to_json(),
                })
            }
            Self::Invite => checked(
                access
                    .preview_invitation(client, scope, &invitation_input(input)?)
                    .await
                    .map_err(found)?,
            )?,
            Self::Approve => {
                let (person, affiliation) = chosen(input)?;
                checked(
                    access
                        .preview_approve(client, scope, id(input)?, person, affiliation)
                        .await
                        .map_err(found)?,
                )?
            }
            Self::Reject => {
                let registration = checked(
                    access
                        .preview_reject(client, scope, id(input)?)
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": format!("Reject the request from {} <{}>", registration.name, registration.email),
                    "before": registration.to_json(),
                })
            }
            Self::Access(active) => {
                let account = checked(
                    access
                        .preview_access(client, scope, id(input)?, *active)
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": if *active {
                        format!("Restore portal access for {} <{}>", account.name, account.email)
                    } else {
                        format!("Revoke portal access for {} <{}>; their portal sessions end now", account.name, account.email)
                    },
                    "before": account_json(&account),
                })
            }
            Self::AccountRole(assigned) => {
                let role = role_code(input)?;
                let change = checked(
                    access
                        .preview_account_role(client, scope, id(input)?, &role, *assigned)
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": if *assigned {
                        format!("Give portal role {} ({}) to {} <{}>", change.role.name, change.role.code, change.account.name, change.account.email)
                    } else {
                        format!("Remove portal role {} ({}) from {} <{}>", change.role.name, change.role.code, change.account.name, change.account.email)
                    },
                    "after": account_with_roles_json(&change.account, &change.roles),
                })
            }
            Self::Revoke => {
                let invitation = checked(
                    access
                        .preview_revoke(client, scope, id(input)?)
                        .await
                        .map_err(found)?,
                )?;
                json!({
                    "summary": format!("Revoke the invitation to {} <{}>; its link stops working", invitation.name, invitation.email),
                    "before": invitation.to_json(),
                })
            }
        };
        Ok(value.into())
    }
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        "core/portal"
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The door's own transaction when it gives one, else its unit's
            // connection (ADR 38).
            match client.transaction() {
                Some(tx) => self.preview_on(tx, scope, input).await,
                None => {
                    let pooled = client.sql_client().await?;
                    self.preview_on(pooled, scope, input).await
                }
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
            let access = access()?;
            let value = match self {
                Self::Site => checked(
                    access
                        .set_options_in(tx, scope, &options_input(input))
                        .await
                        .map_err(found)?,
                )?
                .to_json(),
                Self::Invite => checked(
                    access
                        .invite_in(tx, scope, &invitation_input(input)?)
                        .await
                        .map_err(found)?,
                )?
                .to_json(),
                Self::Approve => {
                    let (person, affiliation) = chosen(input)?;
                    checked(
                        access
                            .approve_in(tx, scope, id(input)?, person, affiliation)
                            .await
                            .map_err(found)?,
                    )?
                    .to_json()
                }
                Self::Reject => checked(
                    access
                        .reject_in(tx, scope, id(input)?)
                        .await
                        .map_err(found)?,
                )?
                .to_json(),
                Self::Access(active) => account_json(&checked(
                    access
                        .set_access_in(tx, scope, id(input)?, *active)
                        .await
                        .map_err(found)?,
                )?),
                Self::AccountRole(assigned) => {
                    let role = role_code(input)?;
                    let change = checked(
                        access
                            .set_account_role_in(tx, scope, id(input)?, &role, *assigned)
                            .await
                            .map_err(found)?,
                    )?;
                    account_with_roles_json(&change.account, &change.roles)
                }
                Self::Revoke => checked(
                    access
                        .revoke_in(tx, scope, id(input)?)
                        .await
                        .map_err(found)?,
                )?
                .to_json(),
            };
            Ok(Output::Data(Data::Json(value)))
        })
    }
}

fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{"page":{"type":"integer","minimum":1,"maximum":1000000},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
fn options_schema() -> Value {
    json!({"type":"object","required":["registration"],"properties":{
        "registration":crate::web::fields::REGISTRATION.input(json!({"description":"Let people ask for an account at /portal/register on the public site; staff approve each request. Off by default."})),
        "version":{"type":"integer","minimum":0,"description":"The version you read; options changed since are refused."},
    }})
}
fn invite_schema() -> Value {
    json!({"type":"object","required":["person_id","name","email"],"properties":{
        "person_id":crate::web::fields::PERSON.input(json!({"minimum":1,"description":"The Person the customer signs in as."})),
        "affiliation_id":crate::web::fields::AFFILIATION.input(json!({"minimum":1,"description":"For a business customer, the Person's affiliation (and so the company) it signs in through. Leave it out for a private individual."})),
        "name":crate::web::fields::NAME.input(json!({"maxLength":255,"description":"The account name; the customer may change it when accepting."})),
        "email":crate::web::fields::EMAIL.input(json!({"maxLength":254,"description":"Where the invitation goes; the customer's sign-in address."})),
    }})
}
fn revoke_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1}}})
}
fn account_json(account: &bilibi_user::CustomerAccount) -> Value {
    json!({"id": account.id, "name": account.name, "email": account.email, "person_id": account.person.get(), "company_id": account.organisation, "active": account.active})
}
fn account_with_roles_json(account: &bilibi_user::CustomerAccount, roles: &[String]) -> Value {
    json!({"id": account.id, "name": account.name, "email": account.email, "person_id": account.person.get(), "company_id": account.organisation, "active": account.active, "roles": roles})
}
fn account_role_schema() -> Value {
    json!({"type":"object","required":["id","role"],"properties":{
        "id":{"type":"integer","minimum":1,"description":"The customer account's id, from core.portal.account.list."},
        "role":{"type":"string","maxLength":200,"description":"Contributed extra portal role code from core.portal.role.list (not portal_customer)."}
    }})
}
fn roles_output() -> Value {
    json!({"type":"object","properties":{"items":{"type":"array","items":{"type":"object","description":"code, name and description of each contributed extra all-portal role."}}}})
}
fn approve_schema() -> Value {
    json!({"type":"object","required":["id","person_id"],"properties":{
        "id":{"type":"integer","minimum":1,"description":"The request's id, from core.portal.registration.list."},
        "person_id":crate::web::fields::PERSON.input(json!({"minimum":1,"description":"The Person the customer signs in as: match or create it with the person operations first."})),
        "affiliation_id":crate::web::fields::AFFILIATION.input(json!({"minimum":1,"description":"For a business customer, the Person's affiliation with its company. Leave it out for a private individual."})),
    }})
}
fn reject_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1,"description":"The request's id, from core.portal.registration.list."}}})
}
fn registrations_output() -> Value {
    json!({"type":"array","items":{"type":"object","description":"id, name, email, company_name (as typed, not a company record), status (unverified, waiting, approved, rejected or expired) and invitation_id once approved."}})
}
fn account_schema() -> Value {
    json!({"type":"object","required":["id"],"properties":{"id":{"type":"integer","minimum":1,"description":"The customer account's id, from core.portal.account.list."}}})
}
fn accounts_output() -> Value {
    json!({"type":"array","items":{"type":"object","description":"id, name, email, person_id, company_id (null for a private customer), active (false once access is revoked) and roles (assigned contributed portal role codes)."}})
}
fn site_output() -> Value {
    json!({"type":"object","description":"site: title and enabled (the public site's, set with base.public.site.set), registration, version and sign_in (the portal sign-in path), or null when the workspace has no public site."})
}
fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object","description":"id, email, name, person_id, affiliation_id, company_id, status (pending, accepted, revoked or expired) and user_id once accepted."}})
}
fn record_output() -> Value {
    json!({"type":"object","description":"The saved record. An invitation's link is emailed, never returned."})
}

const MODULE: &str = "core/portal";
inventory::submit! { Contribution::new(DEFINITIONS, "core/portal.agent", Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: OPTIONS_GET, title: "Read the customer portal options", summary: "The customer portal of this tenant's public site: its title, whether it is on, and whether people may ask for an account. Null when the workspace has no public site.", keywords: &["portal", "customer", "site", "registration"], capability: VIEW, input: empty_schema, output: site_output, handler: Handler::Read(&Read::Site), channels: Channels::Every, step_up: &[] },
        Operation { key: OPTIONS_SET, title: "Set the customer portal options", summary: "Let people ask for a customer account at /portal/register, or stop it. The site itself (title, logo, on or off, hostnames) is set with base.public.site.set.", keywords: &["portal", "customer", "registration", "request", "signup"], capability: MANAGE, input: options_schema, output: record_output, handler: Handler::SafeWrite(&Write::Site), channels: Channels::Every, step_up: &[] },
        Operation { key: LIST, title: "List customer invitations", summary: "This tenant's customer portal invitations, newest first, with their status.", keywords: &["portal", "customer", "invitation", "invite"], capability: VIEW, input: list_schema, output: list_output, handler: Handler::Read(&Read::List), channels: Channels::Every, step_up: &[] },
        Operation { key: INVITE, title: "Invite a customer to the portal", summary: "Email a Person a link to set a password and use the customer portal, as a private individual or through one of the Person's affiliations. Inviting the same address again replaces the earlier link.", keywords: &["portal", "customer", "invitation", "invite", "account"], capability: MANAGE, input: invite_schema, output: record_output, handler: Handler::SafeWrite(&Write::Invite), channels: Channels::Every, step_up: &[] },
        Operation { key: REGISTRATIONS, title: "List requests for a customer account", summary: "Requests people made on this tenant's portal, newest first. A request is confirmed by email before it waits for a decision.", keywords: &["portal", "customer", "registration", "request", "signup"], capability: VIEW, input: list_schema, output: registrations_output, handler: Handler::Read(&Read::Registrations), channels: Channels::Every, step_up: &[] },
        Operation { key: APPROVE, title: "Approve a request for a customer account", summary: "Approve a confirmed request: the customer is invited as the Person you choose (and through one of its affiliations for a business customer), with the request's name and confirmed address. Match or create the Person first.", keywords: &["portal", "customer", "registration", "request", "approve", "invite"], capability: MANAGE, input: approve_schema, output: record_output, handler: Handler::SafeWrite(&Write::Approve), channels: Channels::Every, step_up: &[] },
        Operation { key: REJECT, title: "Reject a request for a customer account", summary: "Reject a confirmed request. The person is not told, and may ask again.", keywords: &["portal", "customer", "registration", "request", "reject"], capability: MANAGE, input: reject_schema, output: record_output, handler: Handler::SafeWrite(&Write::Reject), channels: Channels::Every, step_up: &[] },
        Operation { key: ACCOUNTS, title: "List customer accounts", summary: "This tenant's customer portal accounts, newest first, with whether each still has access and its assigned portal roles.", keywords: &["portal", "customer", "account", "access", "role"], capability: VIEW, input: list_schema, output: accounts_output, handler: Handler::Read(&Read::Accounts), channels: Channels::Every, step_up: &[] },
        Operation { key: ROLES, title: "List extra portal roles", summary: "Contributed all-portal roles beyond portal_customer that staff may assign to a customer account.", keywords: &["portal", "customer", "role", "permission"], capability: VIEW, input: empty_schema, output: roles_output, handler: Handler::Read(&Read::Roles), channels: Channels::Every, step_up: &[] },
        Operation { key: ACCOUNT_ROLE_GRANT, title: "Give a customer an extra portal role", summary: "Assign a contributed all-portal role beyond portal_customer to one customer account, audited as the acting staff member.", keywords: &["portal", "customer", "account", "role", "grant", "assign"], capability: MANAGE, input: account_role_schema, output: record_output, handler: Handler::SafeWrite(&Write::AccountRole(true)), channels: Channels::Every, step_up: &[] },
        Operation { key: ACCOUNT_ROLE_REVOKE, title: "Remove an extra portal role from a customer", summary: "Remove a contributed all-portal role beyond portal_customer from one customer account, audited as the acting staff member.", keywords: &["portal", "customer", "account", "role", "revoke", "remove"], capability: MANAGE, input: account_role_schema, output: record_output, handler: Handler::SafeWrite(&Write::AccountRole(false)), channels: Channels::Every, step_up: &[] },
        Operation { key: ACCOUNT_REVOKE, title: "Revoke a customer's portal access", summary: "Suspend a customer account: it cannot sign in, and every portal session it holds ends at once. Restore it with core.portal.account.restore.", keywords: &["portal", "customer", "account", "revoke", "suspend", "access"], capability: MANAGE, input: account_schema, output: record_output, handler: Handler::SafeWrite(&Write::Access(false)), channels: Channels::Every, step_up: &[] },
        Operation { key: ACCOUNT_RESTORE, title: "Restore a customer's portal access", summary: "Let a revoked customer account sign in again. No session comes back; the customer signs in.", keywords: &["portal", "customer", "account", "restore", "access"], capability: MANAGE, input: account_schema, output: record_output, handler: Handler::SafeWrite(&Write::Access(true)), channels: Channels::Every, step_up: &[] },
        Operation { key: REVOKE, title: "Revoke a customer invitation", summary: "Stop a pending invitation's link from working. An account already made from an accepted invitation is not touched.", keywords: &["portal", "customer", "invitation", "revoke", "cancel"], capability: MANAGE, input: revoke_schema, output: record_output, handler: Handler::SafeWrite(&Write::Revoke), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "core.portal", title: "Customer portal access", summary: "How a tenant's customers get into its portal: the portal site, invitations and what a customer can reach.", keywords: &["portal", "customer", "invitation", "site"], capability: VIEW,
        body: "A tenant's customers sign in to its portal, never to the staff application. The portal lives on the workspace's public site: set it up with base.public.site.set (its title, and enabled true to turn it on) and give it a hostname with base.public.hostname.add; customers sign in at /portal/sign-in on that hostname. While the site is off its pages answer 404 and invitations are refused. Read the portal's state with core.portal.options.get.\n\nA customer account always belongs to a Person. Invite one with core.portal.invitation.create: the person_id, the name and email, and for a business customer the affiliation_id of the company it signs in through. The person gets an email with a one-time link to choose a password; the link expires after the tenant's invitation lifetime (7 days by default). Inviting the same address again replaces the earlier link. List invitations and their status with core.portal.invitation.list and stop a pending one with core.portal.invitation.revoke. List the accounts customers made with core.portal.account.list; core.portal.account.revoke ends a customer's access and sessions at once, and core.portal.account.restore gives it back.\n\nWhen core.portal.options.set has registration on, people may ask for an account at /portal/register. A request is confirmed by an emailed link, then waits for staff: list them with core.portal.registration.list, approve one with core.portal.registration.approve (choose the Person, matching or creating it first, and for a business customer its affiliation; this sends the invitation) or reject it with core.portal.registration.reject. The company name on a request is only what the person typed; nothing is created from it.\n\nA customer sees only portal pages and only its own records; it cannot open staff pages or connect an agent. For each write, run the dry-run check, show the complete preview, wait for explicit approval, then commit the unchanged operations." }],
}) }
