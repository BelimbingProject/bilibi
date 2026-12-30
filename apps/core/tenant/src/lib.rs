//! Tenant provisioning and its page, composing Base Tenancy and
//! `Core.Company.PrimaryCompanyManager` above the operation registry.
mod history;
mod operations;
mod oversight;
mod oversight_web;
mod owner_web;
mod setup_web;
mod web;

use bilibi_agent_api::{Error as ContractError, Result};
use bilibi_company::CompanyService;
use bilibi_database::{Error, MutationTransaction};
use bilibi_session::Sessions;
use bilibi_tenancy::{
    CreateOutcome, Move, MoveRefusal, NewTenant, Scope, TenantErrors, TenantStatus, Tenants,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

pub const SERVICE: &str = "core/tenant.tenants";
pub const RENAME: &str = "core.tenant.tenant.rename";
pub const DETAIL: &str = "core.tenant.tenant.detail";
pub const CREATE: &str = "core.tenant.tenant.create";
pub const LIST: &str = "core.tenant.tenant.list";
pub const GET: &str = "core.tenant.tenant.get";
pub const SUSPEND: &str = "core.tenant.tenant.suspend";
pub const REACTIVATE: &str = "core.tenant.tenant.reactivate";
pub const ADD_OWNER: &str = "core.tenant.tenant.add_owner";
/// The operator console's page of one tenant's setup (`/tenancy/tenants/{id}`, ADR 36).
pub const SETUP_PAGES: &str = "core/tenant.setup-pages";
const PAGES: &str = "core/tenant.pages";

/// The composition facade. No caller supplies a tenant or actor to act as.
pub struct TenantService {
    tenants: Arc<Tenants>,
    sessions: Arc<Sessions>,
    companies: Arc<CompanyService>,
    step_up: Arc<bilibi_step_up::StepUp>,
    oversight: Arc<bilibi_tenancy::Oversight>,
    users: Arc<bilibi_user::UserService>,
}

fn tenant_errors(errors: TenantErrors) -> ContractError {
    ContractError::InvalidInput(
        BTreeMap::from([
            ("name".into(), errors.name),
            ("parent_id".into(), errors.parent_id),
        ])
        .into_iter()
        .filter(|(_, errors)| !errors.is_empty())
        .collect(),
    )
}
fn draft(input: &Value) -> Result<(NewTenant, Vec<String>)> {
    let mut companies = vec![input["primary_company"]
        .as_str()
        .ok_or(Error::Invalid)?
        .to_owned()];
    if let Some(additional) = input.get("additional_companies") {
        for name in additional.as_array().ok_or(Error::Invalid)? {
            companies.push(name.as_str().ok_or(Error::Invalid)?.to_owned());
        }
    }
    Ok((
        NewTenant {
            name: bilibi_agent_api::text_field(input, "name"),
            parent_id: input.get("parent_id").and_then(Value::as_i64),
        },
        companies,
    ))
}
/// An owner refusal on the input field it names.
fn owner_errors(error: bilibi_user::FirstOwnerError) -> ContractError {
    match error {
        bilibi_user::FirstOwnerError::Field(errors) => {
            let mut fields = BTreeMap::<String, Vec<String>>::new();
            for error in errors {
                fields
                    .entry(error.field.into())
                    .or_default()
                    .push(error.message);
            }
            ContractError::InvalidInput(fields)
        }
        bilibi_user::FirstOwnerError::Access(error) => error.into(),
    }
}
/// The owner an input chooses, or its field errors.
fn owner_choice(input: &Value) -> Result<Option<bilibi_user::OwnerChoice>> {
    bilibi_user::OwnerChoice::from_input(input)
        .map_err(|errors| owner_errors(bilibi_user::FirstOwnerError::Field(errors)))
}
fn tenant_json(tenant: &bilibi_tenancy::TenantIdentity) -> Value {
    json!({"id":tenant.id,"parent_id":tenant.parent_id,"name":tenant.name,"name_version":tenant.name_version,"status":tenant.status.as_str(),"is_platform_operator":tenant.is_platform_operator,
        "suspension":tenant.suspension.as_ref().map(|suspension| json!({"at":suspension.at,"reason":suspension.reason}))})
}
/// Whether the caller joins the tenant they create as staff.
fn joins(input: &Value) -> bool {
    input["join_as_staff"].as_bool().unwrap_or(false)
}
/// What joining as staff means for access, for the review.
const JOIN_EFFECT: &str = "You join with the Staff role, and get a desk in the primary company when you first open the tenant. The tenant's owner can see this and remove you.";
/// What the owner choice means for access, for the review.
fn owner_effect(owner: bool, staff: bool) -> &'static str {
    if owner {
        "The owner can sign in to the new tenant and invite its people, with a desk in its primary company from their first visit. An invited owner gets access and the desk after accepting the email invitation."
    } else if staff {
        "The new tenant has no owner yet. Invite one from its setup page."
    } else {
        "Nobody gets access to the new tenant. Choose its first owner later from the Tenants page."
    }
}
/// The move named by a suspend or reactivate operation key.
fn move_of(key: &str) -> Move {
    if key == REACTIVATE {
        Move::Reactivate
    } else {
        Move::Suspend
    }
}
/// What a refused move says to the caller: `reason` problems sit on the reason
/// field, everything else on `tenant_id`.
fn move_refusal(refusal: MoveRefusal, change: Move) -> ContractError {
    let (field, message) = match refusal {
        MoveRefusal::NotFound => return ContractError::NotFound,
        MoveRefusal::Reason(message) => ("reason", message),
        MoveRefusal::Operator => (
            "tenant_id",
            "is the platform operator's own tenant and cannot be suspended".to_owned(),
        ),
        MoveRefusal::NotAllowed(status) => (
            "tenant_id",
            match (change, status) {
                (Move::Suspend, _) => "is already suspended".to_owned(),
                (Move::Reactivate, TenantStatus::Active) => "is not suspended".to_owned(),
                (Move::Reactivate, TenantStatus::Suspended) => "cannot be reactivated".to_owned(),
            },
        ),
    };
    ContractError::InvalidInput(BTreeMap::from([(field.into(), vec![message])]))
}
/// `tenant_id` and the reason a move's input names.
fn move_input(input: &Value) -> Result<(i64, String)> {
    Ok((
        input["tenant_id"].as_i64().ok_or(Error::Invalid)?,
        bilibi_agent_api::text_field(input, "reason"),
    ))
}

impl TenantService {
    /// What a suspend or reactivate would do, with nothing written.
    async fn review_move(
        &self,
        client: &dyn bilibi_agent_api::OperationClient,
        scope: &Scope,
        input: &Value,
        key: &str,
    ) -> Result<Value> {
        let change = move_of(key);
        bilibi_authz::authorize_proof(client, scope, change.capability()).await?;
        let proof = bilibi_tenancy::prove_operator(client, scope).await?;
        let (id, reason) = move_input(input)?;
        let plan = self
            .tenants
            .preview_move_on(client, &proof, id, change, &reason)
            .await?
            .map_err(|refusal| move_refusal(refusal, change))?;
        let (summary, effects) = match change {
            Move::Suspend => (
                format!("Suspend tenant “{}”", plan.tenant.name),
                vec![
                    "Everyone signed in to this tenant is signed out now.",
                    "Nobody can sign in, and agent connections and queued or scheduled jobs of this tenant are refused, until it is reactivated.",
                    "Its data is kept.",
                ],
            ),
            Move::Reactivate => (
                format!("Reactivate tenant “{}”", plan.tenant.name),
                vec!["People can sign in again and agent connections work again. Jobs that were cancelled while it was suspended are not restarted."],
            ),
        };
        Ok(
            json!({"summary":summary,"tenant":tenant_json(&plan.tenant),"to":plan.to.as_str(),"reason":plan.reason,"effects":effects}),
        )
    }
    /// Suspends or reactivates a tenant. Suspending also ends every session
    /// of the tenant in this same transaction, so a rolled-back move signs
    /// nobody out and a committed one leaves nobody signed in.
    async fn move_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
        key: &str,
    ) -> Result<Value> {
        let change = move_of(key);
        bilibi_authz::authorize_operator(tx.sql(), scope, change.capability()).await?;
        let (id, reason) = move_input(input)?;
        self.step_up.require(scope, key, "tenant status").await?;
        let moved = self
            .tenants
            .move_in(tx, scope, id, change, &reason)
            .await?
            .map_err(|refusal| move_refusal(refusal, change))?;
        let ended = match change {
            Move::Suspend => self.sessions.end_tenant(tx, id).await?,
            Move::Reactivate => 0,
        };
        Ok(json!({"tenant":tenant_json(&moved),"sessions_ended":ended}))
    }
    async fn review(
        &self,
        client: &dyn bilibi_agent_api::OperationClient,
        scope: &Scope,
        input: &Value,
    ) -> Result<Value> {
        let sql = client.sql_client().await?;
        let proof = bilibi_authz::authorize_operator(sql, scope, bilibi_tenancy::CREATE).await?;
        let (tenant, names) = draft(input)?;
        let tenant = self
            .tenants
            .preview_on(client, &proof, &tenant)
            .await?
            .map_err(tenant_errors)?;
        let companies = self
            .companies
            .preview_tenant_companies(sql, scope, &names)
            .await?
            .map_err(ContractError::InvalidInput)?;
        let parent = match tenant.parent_id {
            Some(id) => self
                .tenants
                .fetch_on(client, &proof, id)
                .await?
                .map(|tenant| tenant_json(&tenant)),
            None => None,
        };
        let choice = owner_choice(input)?;
        let owner = match &choice {
            Some(choice) => Some(
                self.users
                    .review_first_owner(sql, scope, None, choice)
                    .await
                    .map_err(owner_errors)?
                    .to_json(),
            ),
            None => None,
        };
        let staff = if joins(input) {
            let join = self
                .users
                .review_operator_join(sql, scope, choice.as_ref())
                .await
                .map_err(owner_errors)?;
            Some(
                json!({"name":join.name,"email":join.email,"role":bilibi_authz::STAFF_ROLE,"effect":JOIN_EFFECT}),
            )
        } else {
            None
        };
        Ok(
            json!({"summary":"Create a tenant and its companies","staff":staff, "tenant":{"name":tenant.name,"status":TenantStatus::Active.as_str(),"parent":parent},
            "companies":companies.iter().enumerate().map(|(index,company)| json!({"name":company.name,"code":company.code,"status":company.status,"primary":index==0})).collect::<Vec<_>>(),
            "owner":owner,"access":owner_effect(owner.is_some(), staff.is_some()) }),
        )
    }
    /// What choosing the first owner of an existing tenant would do.
    async fn review_owner(
        &self,
        client: &dyn bilibi_agent_api::OperationClient,
        scope: &Scope,
        input: &Value,
    ) -> Result<Value> {
        let sql = client.sql_client().await?;
        let proof = bilibi_authz::authorize_operator(sql, scope, bilibi_tenancy::CREATE).await?;
        let id = input["tenant_id"].as_i64().ok_or(Error::Invalid)?;
        let tenant = self
            .tenants
            .fetch_on(client, &proof, id)
            .await?
            .ok_or(ContractError::NotFound)?;
        let choice = owner_choice(input)?.ok_or_else(|| {
            ContractError::InvalidInput(BTreeMap::from([(
                "owner_email".into(),
                vec!["can't be blank".into()],
            )]))
        })?;
        let owner = self
            .users
            .review_first_owner(sql, scope, Some(id), &choice)
            .await
            .map_err(owner_errors)?;
        Ok(
            json!({"summary":format!("Choose the first owner of tenant “{}”", tenant.name),"tenant":tenant_json(&tenant),"owner":owner.to_json(),"access":owner_effect(true, false)}),
        )
    }
    /// Makes the chosen owner the first owner of an existing tenant that has
    /// no account, seated in its primary company.
    async fn add_owner_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
    ) -> Result<Value> {
        bilibi_authz::authorize_operator(tx.sql(), scope, bilibi_tenancy::CREATE).await?;
        let id = input["tenant_id"].as_i64().ok_or(Error::Invalid)?;
        let choice = owner_choice(input)?.ok_or(Error::Invalid)?;
        self.step_up
            .require(scope, ADD_OWNER, "tenant owner")
            .await?;
        let company = bilibi_company::primary_company(tx.sql(), id)
            .await?
            .ok_or(ContractError::NotFound)?
            .id
            .get();
        let owner = self
            .users
            .prepare_first_owner_in(tx, scope, (id, company), &choice)
            .await
            .map_err(owner_errors)?;
        Ok(json!({"tenant_id":id,"owner":owner.to_json()}))
    }
    async fn create_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &Value,
    ) -> Result<Value> {
        bilibi_authz::authorize_operator(tx.sql(), scope, bilibi_tenancy::CREATE).await?;
        let (new, names) = draft(input)?;
        // Refuse invalid company input before inserting anything. Both owners
        // check again on this transaction; every failure rolls back the plan.
        self.companies
            .preview_tenant_companies(tx.sql(), scope, &names)
            .await?
            .map_err(ContractError::InvalidInput)?;
        let choice = owner_choice(input)?;
        self.step_up.require(scope, CREATE, "new tenant").await?;
        let receipt = match self.tenants.create_in(tx, scope, &new).await? {
            CreateOutcome::Created(receipt) => receipt,
            CreateOutcome::Refused(errors) => return Err(tenant_errors(errors)),
        };
        let companies = self
            .companies
            .provision_new_tenant_in(tx, scope, &receipt, &names)
            .await?;
        let primary = companies.first().ok_or(Error::Internal)?.id;
        let owner = match &choice {
            Some(choice) => Some(
                self.users
                    .prepare_first_owner_in(tx, scope, (receipt.identity().id, primary), choice)
                    .await
                    .map_err(owner_errors)?
                    .to_json(),
            ),
            None => None,
        };
        let staff = if joins(input) {
            Some(
                self.users
                    .join_created_tenant_in(tx, scope, &receipt, primary, choice.as_ref())
                    .await
                    .map_err(owner_errors)?,
            )
        } else {
            None
        };
        Ok(
            json!({"staff":staff,"tenant":tenant_json(receipt.identity()), "companies":companies.iter().enumerate().map(|(index,company)| json!({"id":company.id,"tenant_id":company.tenant_id,"name":company.name,"code":company.code,"status":company.status,"primary":index==0})).collect::<Vec<_>>(), "owner":owner }),
        )
    }
}

bilibi_step_up::declare!(
    "core/tenant",
    bilibi_step_up::Operation::new(CREATE, "Create a tenant and its companies").floor()
);
bilibi_step_up::declare!(
    "core/tenant",
    bilibi_step_up::Operation::new(SUSPEND, "Suspend a tenant").floor()
);
bilibi_step_up::declare!(
    "core/tenant",
    bilibi_step_up::Operation::new(ADD_OWNER, "Choose the first owner of a tenant").floor()
);
bilibi_step_up::declare!(
    "core/tenant",
    bilibi_step_up::Operation::new(REACTIVATE, "Reactivate a tenant").floor()
);

inventory::submit! {
    bilibi_module_registry::Module {
        id:"core/tenant", layer:bilibi_module_registry::Layer::Core,
        dependencies:&["base/table_columns", "base/agent_api","base/authz","base/audit","base/database","base/datetime","base/grid","base/locale","base/mail","base/menu","base/module_registry","base/session","base/settings","base/step_up","base/tenancy","base/ui","core/company","core/user"], migrations:&[],
        services:&[
            bilibi_module_registry::Service { id:SERVICE, factory:|services| {
                let facade = Arc::new(TenantService {
                    tenants:services.get("base/tenancy.tenants")?, sessions:services.get("base/session.sessions")?, companies:services.get(bilibi_company::SERVICE)?,
                    step_up:services.get(bilibi_step_up::SERVICE)?,
                    oversight:services.get(bilibi_tenancy::OVERSIGHT)?,
                    users:services.get("core/user.accounts")?,
                });
                operations::bind(facade.clone())?;
                Ok(facade)
            } },
            bilibi_module_registry::Service { id:PAGES, factory:|services| Ok(Arc::new(bilibi_ui::page::PageService::<Scope,Error>(Arc::new(web::Pages {
                contracts:services.get(bilibi_agent_api::page::SERVICE)?,
                authorization:services.get("base/tenancy.authorization")?,
                users:services.get("core/user.accounts")?,
                views:services.get(bilibi_grid::PAGE_VIEWS)?,
            })))) },
            bilibi_module_registry::Service { id:oversight_web::PAGES, factory:oversight_web::service },
            bilibi_module_registry::Service { id:SETUP_PAGES, factory:|services| Ok(Arc::new(bilibi_ui::page::PageService::<Scope,Error>(Arc::new(setup_web::Pages {
                mailer:services.get(bilibi_mail::SERVICE)?,
                views:services.get(bilibi_grid::PAGE_VIEWS)?,
                display:services.get("base/datetime.display")?,
                locales:services.get("base/locale.locales")?,
                contracts:services.get(bilibi_agent_api::page::SERVICE)?,
                authentication:services.get("base/tenancy.authentication")?,
                authorization:services.get("base/tenancy.authorization")?,
                users:services.get("core/user.accounts")?,
                grants:services.get("base/authz.grants")?,
            })))) },
        ],
    }
}
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, "core/tenant.tenants", bilibi_module_registry::Provenance { module:"core/tenant", source:file!(), line:line!() }, &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method:bilibi_module_registry::contributions::Method::Get, path:"/tenancy/tenants", service:PAGES, operation:"tenants", access:bilibi_module_registry::contributions::Access::AnyOf(&[bilibi_tenancy::LIST,bilibi_tenancy::VIEW]), framed:true,
}) }
// One tenant's setup from the operator console (ADR 36), on the one platform
// setup capability.
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, "core/tenant.tenant", bilibi_module_registry::Provenance { module:"core/tenant", source:file!(), line:line!() }, &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method:bilibi_module_registry::contributions::Method::Get, path:"/tenancy/tenants/{id}", service:SETUP_PAGES, operation:"tenant", access:bilibi_module_registry::contributions::Access::OperatorCapability(bilibi_tenancy::SETUP), framed:true,
}) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, SETUP_PAGES, bilibi_module_registry::Provenance { module:"core/tenant", source:file!(), line:line!() }, &bilibi_module_registry::contributions::PageWrites {
    service:SETUP_PAGES, contracts:&[("invite","core.user.invitation.create"),("save_setting","base.settings_editor.tenant.set"),("turn_on_setting","base.settings_editor.tenant.set"),("turn_off_setting","base.settings_editor.tenant.set"),("save_setting","base.settings_editor.tenant.restore"),("restore_setting","base.settings_editor.tenant.restore"),("confirm_revoke","core.user.invitation.revoke"),("confirm_resend","core.user.invitation.resend"),("save_company","core.company.update"),("confirm_suspend",SUSPEND),("confirm_reactivate",REACTIVATE)],
    pending:bilibi_module_registry::contributions::Pending::None,
}) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, PAGES, bilibi_module_registry::Provenance { module:"core/tenant", source:file!(), line:line!() }, &bilibi_module_registry::contributions::PageWrites {
    service:PAGES, contracts:&[("save_field",RENAME),("create",CREATE),("confirm_suspend",SUSPEND),("confirm_reactivate",REACTIVATE),("confirm_owner",ADD_OWNER)], pending:bilibi_module_registry::contributions::Pending::None,
}) }

bilibi_menu::contribute!(
    "core/tenant",
    bilibi_menu::MenuItem::container("admin.tenancy", "Tenancy")
        .icon("building-library")
        .under("admin")
        .order(80)
);
bilibi_menu::contribute!(
    "core/tenant",
    bilibi_menu::MenuItem::page("admin.tenancy.tenant", "Tenants", "/tenancy/tenants")
        .under("admin.tenancy")
        .requires(bilibi_menu::Requirement::Capability(bilibi_tenancy::LIST))
        .order(10)
);

/// Names tenants in another list's column: the reader's own, and every tenant
/// for the platform operator, whose lists cross tenants.
fn tenant_names<'a>(
    client: &'a dyn bilibi_tenancy::ReadClient,
    scope: &'a bilibi_tenancy::Scope,
    ids: &'a [String],
) -> bilibi_tenancy::ProofFuture<'a, std::collections::HashMap<String, String>> {
    Box::pin(async move {
        let operator = match bilibi_tenancy::prove_operator(client, scope).await {
            Ok(_) => true,
            Err(bilibi_database::Error::Forbidden) => false,
            Err(error) => return Err(error),
        };
        Ok(client
            .query(
                "SELECT id::text,name FROM tenants WHERE id=ANY($1::text[]::bigint[]) AND ($2 OR id=$3)",
                &[&ids, &operator, &scope.tenant()],
            )
            .await?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    })
}
bilibi_table_columns::owned_table! { "core/tenant",
    bilibi_table_columns::OwnedTable::new("tenants")
        .named(bilibi_table_columns::NameSource::Read(tenant_names))
}
