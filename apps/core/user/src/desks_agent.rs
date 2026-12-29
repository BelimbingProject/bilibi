//! Desk operation contract.
use crate::{desk_list, desks, desks_all, UserService};
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
    DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();
pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate desk operation binding".into())
    })
}

fn assigned(input: &Value) -> bilibi_agent_api::Result<bool> {
    input["assigned"]
        .as_bool()
        .ok_or_else(|| bilibi_agent_api::invalid("assigned", "must be true or false"))
}

fn user_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["user_id"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("user_id", "must be a positive ID"))
}

fn args(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<(i64, i64, bool)> {
    let company = bilibi_agent_api::work_company_id(scope, input)?;
    let assigned = assigned(input)?;
    Ok((company, user_id(input)?, assigned))
}

fn if_missing(input: &Value) -> bool {
    input["if_missing"] == true
}

struct Set;
impl Set {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        plan: &dyn OperationClient,
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let (company, user, assigned) = args(scope, input)?;
        match desks::check(client, scope, company, user, false, assigned, false).await {
            Ok(()) => {}
            Err(Error::Forbidden) if assigned => {
                bilibi_company::preview_writable_company(plan, company, "company_id")?;
                return Err(Error::Forbidden.into());
            }
            Err(error) => return Err(error.into()),
        }
        if if_missing(input) {
            crate::missing_desks::require_missing(client, scope, user, assigned).await?;
        }
        if assigned {
            bilibi_company::preview_writable_company(plan, company, "company_id")?;
        }
        if !assigned {
            for affected in desks::staffing_accounts(client, scope, &[company], &[user]).await? {
                plan.reserve_account_credentials(scope.tenant(), affected);
            }
        } else if scope.user() == user {
            plan.reserve_account_credentials(scope.tenant(), user);
        }
        Ok(json!({
            "summary": if assigned {
                "Give this staff member a desk in the company"
            } else {
                "Remove this staff member's desk in the company"
            },
            "user_id": user,
            "company_id": company,
            "assigned": assigned,
        })
        .into())
    }
}

impl WriteHandler for Set {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/users/{id}",
            "/user_id",
        ))
    }
    /// One's own first desk changes the workplace the write runs as.
    fn begins_caller_workplace(&self) -> bool {
        true
    }
    fn accepts_references(&self) -> &'static [(&'static str, &'static str)] {
        &[("company_id", "company")]
    }
    fn preview_dependent<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        references: &'a bilibi_agent_api::PlanReferences,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            references.require(self.accepts_references())?;
            let assigned = assigned(input)?;
            if !assigned {
                return Err(bilibi_agent_api::invalid(
                    "assigned",
                    "a company created in this plan has no desk to remove; assign one instead",
                ));
            }
            let user = user_id(input)?;
            let sql = client.transaction().ok_or(Error::Internal)?;
            // The company is a same-plan reference, so its own reach and
            // writability are proved at commit; everything else is checked now.
            // A new company can never be the actor's current one, so commit
            // will require tenant-wide reach. Check that first: the desk
            // capability's own reach check would otherwise report itself.
            if scope.principal().is_none() {
                bilibi_authz::authorize_key(sql, scope, bilibi_company::TENANT_WIDE).await?;
            }
            bilibi_authz::authorize_key(sql, scope, crate::DESK_MANAGE).await?;
            desks::check_user(sql, scope, user, false, assigned).await?;
            if if_missing(input) {
                crate::missing_desks::require_missing(sql, scope, user, assigned).await?;
            }
            if scope.user() == user {
                client.reserve_account_credentials(scope.tenant(), user);
            }
            Ok(json!({
                "summary": "Give this staff member a desk in the new company",
                "user_id": user,
                "company_id": input["company_id"],
                "assigned": true,
            })
            .into())
        })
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
                Some(tx) => self.preview_on(tx, client, scope, input).await,
                None => {
                    let unit = client.sql_client().await?;
                    self.preview_on(unit, client, scope, input).await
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
            let (company, user, assigned) = args(scope, input)?;
            let users = USERS.get().ok_or(Error::Internal)?;
            let mut result = users
                .change_desk_in(tx, scope, company, user, assigned, if_missing(input))
                .await?;
            let company_name: String = tx
                .sql()
                .query_one(
                    "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &company],
                )
                .await
                .map_err(Error::from)?
                .get(0);
            result["company_name"] = json!(company_name);
            result["path"] = json!(format!("/users/{user}"));
            Ok(result.into())
        })
    }
}

fn all_desks_flag(input: &Value) -> bilibi_agent_api::Result<bool> {
    input["all_desks"]
        .as_bool()
        .ok_or_else(|| bilibi_agent_api::invalid("all_desks", "must be true or false"))
}

struct SetAll;
impl SetAll {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        plan: &dyn OperationClient,
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let user = user_id(input)?;
        let all_desks = all_desks_flag(input)?;
        desks_all::check_all_desks(client, scope, user, false, all_desks).await?;
        plan.reserve_account_credentials(scope.tenant(), user);
        if scope.principal().is_none() {
            plan.reserve_account_credentials(scope.tenant(), scope.user());
        }
        Ok(json!({
            "summary": if all_desks {
                "Give this staff member access to all operating companies"
            } else {
                "Limit this staff member to their listed desks"
            },
            "user_id": user,
            "all_desks": all_desks,
        })
        .into())
    }
}

impl WriteHandler for SetAll {
    fn changes_caller_desk(&self, scope: &Scope, input: &Value) -> bool {
        user_id(input).is_ok_and(|user| user == scope.user())
            && matches!(all_desks_flag(input), Ok(false))
    }

    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record_input(
            "/users/{id}",
            "/user_id",
        ))
    }
    fn begins_caller_workplace(&self) -> bool {
        true
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            match client.transaction() {
                Some(tx) => self.preview_on(tx, client, scope, input).await,
                None => {
                    let unit = client.sql_client().await?;
                    self.preview_on(unit, client, scope, input).await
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
            let user = user_id(input)?;
            let all_desks = all_desks_flag(input)?;
            let users = USERS.get().ok_or(Error::Internal)?;
            let mut result = users.set_all_desks_in(tx, scope, user, all_desks).await?;
            result["path"] = json!(format!("/users/{user}"));
            Ok(result.into())
        })
    }
}

fn all_schema() -> Value {
    json!({
        "type": "object",
        "required": ["user_id", "all_desks"],
        "properties": {
            "user_id": {"type": "integer", "minimum": 1, "description": "Staff account ID."},
            "all_desks": {"type": "boolean", "description": "True to grant access to every operating company, false to restrict to listed desks."}
        }
    })
}
fn all_output() -> Value {
    json!({"type": "object", "description": "The all-desks readback: user_id, all_desks, and path to the User page."})
}

fn schema() -> Value {
    json!({
        "type": "object",
        "required": ["user_id", "assigned"],
        "properties": {
            "company_id": {"type": "integer", "minimum": 1, "description": "Company to manage the desk in. Omit to use your current working company."},
            "user_id": {"type": "integer", "minimum": 1, "description": "Staff account ID."},
            "assigned": {"type": "boolean"},
            "if_missing": {"type": "boolean", "description": "Assign only if this active staff account still has no desk. Requires permission to list users."}
        }
    })
}
fn output() -> Value {
    json!({"type": "object", "description": "The desk readback: user_id, company_id, company_name, assigned, and path to the User page."})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.desks",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions {
    operations:&[
        Operation {key:"core.user.desk.list",title:"List staff and their desks",summary:"List staff accounts and their desks for the tenant or one company.",keywords:&["desk","desks","staff","company","access","who"],capability:crate::contributions::VIEW,input:desk_list::list_schema,output:desk_list::list_output,handler:Handler::Read(&desk_list::List),channels:Channels::Every,step_up:&[]},
        Operation {key:"core.user.desk.set",title:"Assign or remove a desk",summary:"Assign or remove a staff account's desk in an operating company.",keywords:&["desk","work","company","access"],capability:crate::DESK_MANAGE,input:schema,output,handler:Handler::SafeWrite(&Set),channels:Channels::Every,step_up:&[]},
        Operation {key:"core.user.desk.all.set",title:"Turn all desks on or off",summary:"Turn access to every operating company on or off for a staff account.",keywords:&["desk","desks","all","company","access"],capability:crate::DESK_MANAGE,input:all_schema,output:all_output,handler:Handler::SafeWrite(&SetAll),channels:Channels::Every,step_up:&[]}],guides:&[],
}) }
