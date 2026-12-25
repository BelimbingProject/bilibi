//! Operation adapters for the Tenancy directory and tenant provisioning.
use crate::{
    tenant_json, TenantService, ADD_OWNER, CREATE, DETAIL, GET, LIST, REACTIVATE, RENAME, SUSPEND,
};
use bilibi_agent_api::{
    json::{Data, Output, Page},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static BOUND: OnceLock<Arc<TenantService>> = OnceLock::new();
pub(super) fn bind(facade: Arc<TenantService>) -> bilibi_module_registry::Result<()> {
    BOUND.set(facade).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate tenant binding".into())
    })
}
pub(super) fn facade() -> bilibi_agent_api::Result<&'static TenantService> {
    BOUND.get().map(Arc::as_ref).ok_or(Error::Internal.into())
}
struct Create;
impl WriteHandler for Create {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        Some(bilibi_agent_api::CreatedRecord {
            kind: "tenant",
            id_pointer: "/tenant/id",
        })
    }
    fn owner(&self) -> &'static str {
        "core/tenant"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/tenancy/tenants/{id}",
            "/tenant/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(facade()?.review(client, scope, input).await?.into()) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(facade()?.create_in(tx, scope, input).await?.into()) })
    }
}
struct AddOwner;
impl WriteHandler for AddOwner {
    fn owner(&self) -> &'static str {
        "core/tenant"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/tenancy/tenants/{id}",
            "/tenant_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(facade()?.review_owner(client, scope, input).await?.into()) })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(facade()?.add_owner_in(tx, scope, input).await?.into()) })
    }
}
/// Directory entries with `needs_owner`: whether the tenant has no account
/// yet, so an operator may still choose its first owner.
async fn directory_json(
    facade: &TenantService,
    client: &dyn OperationClient,
    tenants: &[bilibi_tenancy::TenantIdentity],
) -> bilibi_agent_api::Result<Vec<Value>> {
    let ids: Vec<i64> = tenants.iter().map(|tenant| tenant.id).collect();
    let open = facade
        .users
        .tenants_without_accounts(client.sql_client().await?, &ids)
        .await?;
    let sql = client.sql_client().await?;
    let mut entries = Vec::with_capacity(tenants.len());
    for tenant in tenants {
        let mut entry = tenant_json(tenant);
        entry["needs_owner"] = json!(open.contains(&tenant.id) && !tenant.is_platform_operator);
        entry["primary_company"] = json!(bilibi_company::primary_company(sql, tenant.id)
            .await?
            .map(|company| company.display_name));
        entries.push(entry);
    }
    Ok(entries)
}
fn rename_identity(tenant: &bilibi_tenancy::TenantIdentity) -> Value {
    json!({"id":tenant.id,"name":tenant.name,"name_version":tenant.name_version})
}

struct Rename;
impl WriteHandler for Rename {
    fn owner(&self) -> &'static str {
        "core/tenant"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/tenancy/tenants/{id}",
            "/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = input["tenant_id"].as_i64().ok_or(Error::Invalid)?;
            let version = input["version"].as_i64().ok_or(Error::Invalid)?;
            let (tenant, name) = facade()?
                .tenants
                .preview_rename(
                    client,
                    scope,
                    id,
                    &bilibi_agent_api::text_field(input, "name"),
                )
                .await?
                .map_err(crate::tenant_errors)?;
            if tenant.name_version != version {
                return Err(bilibi_agent_api::record_changed(tenant.name_version));
            }
            Ok(json!({"summary":format!("Rename tenant “{}” to “{}”", tenant.name, name), "tenant":rename_identity(&tenant), "name":name}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = input["tenant_id"].as_i64().ok_or(Error::Invalid)?;
            let version = input["version"].as_i64().ok_or(Error::Invalid)?;
            let tenant = facade()?
                .tenants
                .rename_in(
                    tx,
                    scope,
                    id,
                    &bilibi_agent_api::text_field(input, "name"),
                    version,
                )
                .await?
                .map_err(crate::tenant_errors)?;
            Ok(rename_identity(&tenant).into())
        })
    }
}
struct Detail;
impl ReadHandler for Detail {
    fn owner(&self) -> &'static str {
        "core/tenant"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let id = input["tenant_id"]
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or(Error::Invalid)?;
            let tenant = facade()?.tenants.read_for_rename(client, scope, id).await?;
            Ok(rename_identity(&tenant).into())
        })
    }
}
/// Suspend or reactivate: one handler, the operation key says which move.
struct MoveWrite(&'static str);
impl WriteHandler for MoveWrite {
    fn owner(&self) -> &'static str {
        "core/tenant"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/tenancy/tenants/{id}",
            "/tenant/id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            Ok(facade()?
                .review_move(client, scope, input, self.0)
                .await?
                .into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move { Ok(facade()?.move_in(tx, scope, input, self.0).await?.into()) })
    }
}
enum Read {
    List,
    Get,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "core/tenant"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let facade = facade()?;
            let proof = bilibi_authz::authorize_operator(
                client.sql_client().await?,
                scope,
                bilibi_tenancy::LIST,
            )
            .await?;
            match self {
                Self::List => {
                    let page = input["page"].as_i64().unwrap_or(1);
                    let size = input["page_size"].as_i64().unwrap_or(25);
                    let (entries, total) = facade
                        .tenants
                        .search_on(
                            client,
                            &proof,
                            input["search"].as_str().unwrap_or_default(),
                            page,
                            size,
                        )
                        .await?;
                    Ok(Output::Page(Page {
                        entries: Data::Json(json!(directory_json(facade, client, &entries).await?)),
                        page: page as u64,
                        page_size: size as u64,
                        total: total as u64,
                    }))
                }
                Self::Get => {
                    let tenant = facade
                        .tenants
                        .fetch_on(
                            client,
                            &proof,
                            input["tenant_id"].as_i64().ok_or(Error::Invalid)?,
                        )
                        .await?
                        .ok_or(bilibi_agent_api::Error::NotFound)?;
                    Ok(
                        directory_json(facade, client, std::slice::from_ref(&tenant))
                            .await?
                            .pop()
                            .ok_or(Error::Internal)?
                            .into(),
                    )
                }
            }
        })
    }
}
fn create_schema() -> Value {
    json!({"type":"object","required":["name","primary_company"],"properties":{
        "name":crate::web::fields::NAME.input(json!({"maxLength":255})),"parent_id":crate::web::fields::PARENT.input(json!({"minimum":1})),        "primary_company":crate::web::fields::PRIMARY_COMPANY.input(json!({"maxLength":160})),"additional_companies":crate::web::fields::ADDITIONAL_COMPANIES.input(json!({"items":{"type":"string","maxLength":160}})),
        "owner_email":owner_email_property(),
        "join_as_staff":crate::web::fields::JOIN_AS_STAFF.input(json!({"description":"True adds your person's own sign-in to the new tenant with the Staff role and a desk in its primary company, while someone else owns it. Only possible while creating the tenant. Refused when owner_email is their own address: they would be the owner."}))
    }})
}
fn owner_email_property() -> Value {
    crate::web::fields::OWNER_EMAIL.input(json!({"maxLength":255,"description":"Who becomes the tenant's first owner. Your person's own sign-in email makes that sign-in an owner member, so they can switch into the tenant and invite its people. Any other address is invited by email as a new owner sign-in; an address that already has a sign-in is refused. Leave it out and nobody gets access."}))
}
fn add_owner_schema() -> Value {
    json!({"type":"object","required":["tenant_id","owner_email"],"properties":{"tenant_id":{"type":"integer","minimum":1},"owner_email":owner_email_property()}})
}
fn add_owner_output() -> Value {
    json!({"type":"object","description":"Review: the tenant, the owner {kind own_sign_in or invitation, name, email} and what access it gives. Commit: tenant_id and owner {user_id, kind, email, status active or invited, desk {company_id, assigned, given}}; given says when the owner gets that desk."})
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{"search":{"type":"string","maxLength":255},"page":{"type":"integer","minimum":1,"maximum":1000000},"page_size":{"type":"integer","minimum":1,"maximum":100}}})
}
fn get_schema() -> Value {
    json!({"type":"object","required":["tenant_id"],"properties":{"tenant_id":{"type":"integer","minimum":1}}})
}
fn detail_schema() -> Value {
    json!({"type":"object","required":["tenant_id"],"properties":{"tenant_id":{"type":"integer","minimum":1,"maximum":i64::MAX}}})
}
fn rename_schema() -> Value {
    json!({"type":"object","required":["tenant_id","name","version"],"properties":{"tenant_id":{"type":"integer","minimum":1},"name":{"type":"string","maxLength":255},"version":{"type":"integer","minimum":1}}})
}
fn move_schema() -> Value {
    json!({"type":"object","required":["tenant_id","reason"],"properties":{"tenant_id":{"type":"integer","minimum":1},"reason":{"type":"string","maxLength":bilibi_tenancy::REASON_MAX}}})
}
fn move_output() -> Value {
    json!({"type":"object","description":"Review: the tenant, the status it moves to, the reason and what the move does. Commit: the tenant as it now stands and, for a suspension, how many sessions ended."})
}
fn tenant_output() -> Value {
    json!({"type":"object","description":"Tenant identity: id, parent_id, name, primary_company (name, or null if none), status (active or suspended), is_platform_operator, needs_owner (true while the tenant has no account, so core.tenant.tenant.add_owner can choose its first owner) and, while suspended, suspension {at, reason}. A tenant id does not change the caller's scope."})
}
fn rename_output() -> Value {
    json!({"type":"object","description":"Tenant identity: id, name and name_version. The rename review also includes the proposed name and summary."})
}
fn list_output() -> Value {
    json!({"type":"array","items":tenant_output()})
}
fn create_output() -> Value {
    json!({"type":"object","description":"Review: tenant, parent facts, companies with generated codes and primary flag, the chosen owner and what access it gives, and staff {name, email, role, effect} when your person joins. Commit: created tenant and companies including their ids and tenant_id, and, when one was chosen, owner {user_id, kind, email, status, desk {company_id, assigned, given}}, and staff {user_id, name, email, role, desk} when your person joined; given says when they get that desk."})
}
inventory::submit! { Contribution::new(DEFINITIONS,"core/tenant",Provenance { module:"core/tenant",source:file!(),line:line!() },&Definitions {
    operations:&[
        Operation { key:DETAIL,title:"Read a tenant for rename",summary:"Read your tenant, or any tenant as an installation operator, for a rename.",keywords:&["tenant","workspace","read"],capability:bilibi_tenancy::VIEW,input:detail_schema,output:rename_output,handler:Handler::Read(&Detail),channels:Channels::Every,step_up:&[] },
        Operation { key:RENAME,title:"Rename a tenant",summary:"Rename your tenant, or any tenant as an installation operator. The version prevents stale changes.",keywords:&["tenant","workspace","rename"],capability:bilibi_tenancy::RENAME,input:rename_schema,output:rename_output,handler:Handler::SafeWrite(&Rename),channels:Channels::Every,step_up:&[] },
        Operation { key:LIST,title:"Search tenants",summary:"Find tenants in the platform directory by name. Requires operator standing and the tenant-list capability.",keywords:&["tenant","customer","workspace","search","find"],capability:bilibi_tenancy::LIST,input:list_schema,output:list_output,handler:Handler::Read(&Read::List),channels:Channels::Every,step_up:&[] },
        Operation { key:GET,title:"Read a tenant",summary:"Read one tenant's name, parent, status and operator marker. This grants no access to its business data.",keywords:&["tenant","customer","workspace","read"],capability:bilibi_tenancy::LIST,input:get_schema,output:tenant_output,handler:Handler::Read(&Read::Get),channels:Channels::Every,step_up:&[] },
        Operation { key:SUSPEND,title:"Suspend a tenant",summary:"Suspend a tenant with a reason: its people are signed out and nobody can sign in, connect an agent or run its jobs until it is reactivated. Its data is kept. Requires operator standing, tenant-suspend capability and the 2FA policy.",keywords:&["tenant","customer","workspace","suspend","lock","disable","block"],capability:bilibi_tenancy::SUSPEND,input:move_schema,output:move_output,handler:Handler::SafeWrite(&MoveWrite(SUSPEND)),channels:Channels::Every,step_up:&[SUSPEND] },
        Operation { key:REACTIVATE,title:"Reactivate a tenant",summary:"Lift a tenant's suspension with a reason: people can sign in and agents connect again. Jobs cancelled during the suspension are not restarted. Requires operator standing, tenant-reactivate capability and the 2FA policy.",keywords:&["tenant","customer","workspace","reactivate","unsuspend","enable","restore"],capability:bilibi_tenancy::REACTIVATE,input:move_schema,output:move_output,handler:Handler::SafeWrite(&MoveWrite(REACTIVATE)),channels:Channels::Every,step_up:&[REACTIVATE] },
        Operation { key:ADD_OWNER,title:"Choose the first owner of a tenant",summary:"Give a tenant that has no account yet its first owner by email: your person's own sign-in email makes them an owner member; another address is invited as a new sign-in. Requires operator standing, tenant-create capability and the 2FA policy.",keywords:&["tenant","customer","workspace","owner","access","member","switch","invite"],capability:bilibi_tenancy::CREATE,input:add_owner_schema,output:add_owner_output,handler:Handler::SafeWrite(&AddOwner),channels:Channels::Every,step_up:&[ADD_OWNER] },
        Operation { key:CREATE,title:"Create a tenant and its companies",summary:"Provision a new tenant with its primary company and optional additional companies, atomically, and optionally its first owner by email (your person's own sign-in, or an invitation). join_as_staff adds your person as staff while someone else owns it. Requires operator standing, tenant-create capability and the tenant's 2FA policy.",keywords:&["tenant","customer","workspace","create","provision","company","companies","set up a new business","new workspace"],capability:bilibi_tenancy::CREATE,input:create_schema,output:create_output,handler:Handler::SafeWrite(&Create),channels:Channels::Every,step_up:&[CREATE] },
    ],
    guides:&[Guide { key:"core.tenant.setup",title:"Set up another tenant without switching",summary:"As the platform operator, run a customer tenant's members, invitations, roles, companies and settings from your own connection; its business records stay closed.",keywords:&["tenant","setup","operator","owner","invite","members","roles","company","registration","settings","onboard"],capability:bilibi_tenancy::LIST,
        body:"Find the tenant with core.tenant.tenant.list, then pass its id as tenant_id to read, plan and commit (MCP), or as tenant_id beside input or operations in the /api/v1 body. The call then runs on that tenant's setup as you: you need no membership there and do not switch. Only setup operations are admitted, while you hold admin.tenancy.tenant.setup.manage: members, invitations and roles (core.user.invitation.list, .create, .revoke, base.authz_agent.role.list, .role.create, .capability.list, .principal_role.set), desks (core.user.desk.list, core.user.desk.set), the tenant's own companies (its primary company, the companies in its hierarchy and the companies its staff have desks in) with their own facts (core.company.list, core.company.get, core.company.update with legal_name, registration_number, tax_id and the other own facts), and the settings its administrators manage (base.settings_editor.tenant.list, .set, .restore). The tenant's trade organisations (customers, vendors, prospects, partners), company relationships and relationship roles are business data. Every other operation is the tenant's business data and is refused with missing_capability, even when you hold it in your own tenant; that refusal is expected, not a fault. An owner added with your person's own sign-in gets a contact record and a desk in the primary company when they first open the tenant, or at once with core.user.desk.set (that company_id, the owner's user_id, assigned true). Someone who joined as staff while creating the tenant gets theirs the same way, and their role there is for its Tenant Owner to change. Anyone else without a contact record gets their first desk when they accept their invitation or from an administrator in the tenant. Show the review as for any write and commit the unchanged operations after approval. Writes land in that tenant's audit trail, attributed to you. A step_up_required answer asks for your own current 2FA code. You give an invitee any of the tenant's staff roles by code in roles or by ID in role_ids; the tenant's own administrators see every invitation you send." }, Guide { key:"core.tenant.rename",title:"Rename a tenant",summary:"Review and rename your tenant or, as an operator, another tenant.",keywords:&["tenant","workspace","rename"],capability:bilibi_tenancy::RENAME,
        body:"Read core.tenant.tenant.detail with your tenant_id, or another tenant_id when acting as the installation operator. Plan core.tenant.tenant.rename with that id, its current name_version as version, and the new name. Show the review and commit only after approval. The name is trimmed, required and at most 255 characters; a stale version is refused. Tenant owners can rename only their own tenant; operators can rename other tenants if they hold the capability." }, Guide { key:"core.tenant",title:"Tenants and their companies",summary:"Provision a customer's separate workspace with its companies, using the platform operator's standing.",keywords:&["tenant","workspace","customer","companies","provision"],capability:bilibi_tenancy::LIST,
        body:"A tenant is a customer's separate data boundary; a company is an organisation inside it. Search core.tenant.tenant.list before creating. Read one with core.tenant.tenant.get. To create Acme with three companies, plan core.tenant.tenant.create with name Acme, primary_company Acme Trading and additional_companies [Acme Industrial, Acme Auto]. Show the review including generated company codes, then commit after the person approves. The entire tenant, companies and primary assignment commit together, attributed to your person. A step_up_required refusal asks for your person's current authenticator code; retry the same plan with step_up_code. To stop a tenant's access, plan core.tenant.tenant.suspend with tenant_id and a reason; commit it only after your person approves, because everyone signed in to that tenant is signed out at once. core.tenant.tenant.reactivate lifts it. The platform operator's own tenant cannot be suspended. Create needs the platform operator's tenant-create capability; suspend needs tenant-suspend and reactivate needs tenant-reactivate. Never substitute core.company.create: that creates only in your current tenant. By default creating a tenant gives nobody access to it. To set up and try a customer's tenant that someone else owns, plan the create with join_as_staff true and the customer's address in owner_email (or no owner yet; invite one later with core.user.invitation.create, the new tenant_id and the tenant_owner role): your person joins with the Staff role and a desk in the primary company, and this connection can move there with core.agent.tenant.switch. It is only possible while creating; afterwards an administrator of that tenant invites them. To own it instead, plan the create with owner_email set to your person's own sign-in email (ask them, or read it from their account): their sign-in becomes an owner member, and you can then move this connection there with core.agent.tenant.switch. Any other owner_email is invited by email as a new owner sign-in; an address that already has another sign-in is refused. The review names the owner by name and email; show it to your person. A tenant that already exists with no account (needs_owner true in core.tenant.tenant.list) gets its first owner the same way through core.tenant.tenant.add_owner. Creating a tenant never switches your connection by itself. Impersonation is unavailable to agents." }],
}) }
