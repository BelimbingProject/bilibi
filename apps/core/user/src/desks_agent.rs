//! Desk operation contract.
use crate::{desk_list, desks, UserService};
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

enum Target {
    Person(i64),
    User(i64),
}

fn assigned(input: &Value) -> bilibi_agent_api::Result<bool> {
    input["assigned"]
        .as_bool()
        .ok_or_else(|| bilibi_agent_api::invalid("assigned", "must be true or false"))
}

fn target(input: &Value, assigned: bool) -> bilibi_agent_api::Result<Target> {
    let person = input.get("person_id").filter(|v| !v.is_null());
    let user = input.get("user_id").filter(|v| !v.is_null());
    Ok(match (person, user) {
        (Some(value), None) => Target::Person(
            value
                .as_i64()
                .filter(|v| *v > 0)
                .ok_or_else(|| bilibi_agent_api::invalid("person_id", "must be a positive ID"))?,
        ),
        (None, Some(value)) if assigned => Target::User(
            value
                .as_i64()
                .filter(|v| *v > 0)
                .ok_or_else(|| bilibi_agent_api::invalid("user_id", "must be a positive ID"))?,
        ),
        (None, Some(_)) => {
            return Err(bilibi_agent_api::invalid(
                "user_id",
                "Pass person_id when removing a desk.",
            ));
        }
        (Some(_), Some(_)) => {
            return Err(bilibi_agent_api::invalid(
                "person_id",
                "Pass either person_id or user_id, not both.",
            ));
        }
        (None, None) => {
            return Err(bilibi_agent_api::invalid(
                "person_id",
                "Pass person_id (or user_id when assigning a desk).",
            ));
        }
    })
}

fn args(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<(i64, Target, bool)> {
    let company = bilibi_agent_api::work_company_id(scope, input)?;
    let assigned = assigned(input)?;
    Ok((company, target(input, assigned)?, assigned))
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
        let (company, target, assigned) = args(scope, input)?;
        let checked = match target {
            Target::Person(person) => {
                desks::check(client, scope, company, person, false, assigned).await
            }
            Target::User(user_id) => desks::check_staff_desk(client, scope, company, user_id).await,
        };
        match checked {
            Ok(()) => {}
            Err(Error::Forbidden) if assigned => {
                bilibi_company::preview_writable_company(plan, company, "company_id")?;
                return Err(Error::Forbidden.into());
            }
            Err(error) => return Err(error.into()),
        }
        if let Target::User(user_id) = target {
            if scope.user() == user_id
                && scope.setup_operator().is_none()
                && scope.actor().person().is_none()
            {
                // Linking one's own first Person ends the account's other
                // credentials, so commit locks them before anything else.
                plan.reserve_account_credentials(scope.tenant(), user_id);
            }
        }
        if assigned {
            bilibi_company::preview_writable_company(plan, company, "company_id")?;
        }
        let preview = match target {
            Target::Person(person) => json!({
                "summary": if assigned { "Give this person a desk in the company" } else { "Remove this person's desk in the company" },
                "person_id": person,
                "company_id": company,
                "assigned": assigned,
            }),
            Target::User(user_id) => json!({
                "summary": "Give this staff member a desk in the company",
                "user_id": user_id,
                "company_id": company,
                "assigned": true,
            }),
        };
        Ok(preview.into())
    }
}

impl WriteHandler for Set {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed("/tenant"))
    }
    fn resolve_page(&self, input: &Value, _output: &Value) -> Option<bilibi_agent_api::ResultPage> {
        if input.get("person_id").and_then(Value::as_i64).is_some() {
            Some(bilibi_agent_api::ResultPage::record_input(
                "/contacts/{id}",
                "/person_id",
            ))
        } else if input.get("user_id").and_then(Value::as_i64).is_some() {
            Some(bilibi_agent_api::ResultPage::record_input(
                "/users/{id}",
                "/user_id",
            ))
        } else {
            self.page()
        }
    }
    /// One's own first desk, and the Person it creates when there is none.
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
            let target = target(input, assigned)?;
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
            let preview = match target {
                Target::Person(person) => {
                    desks::check_person(sql, scope, person, false, assigned).await?;
                    json!({
                        "summary": if assigned { "Give this person a desk in the new company" } else { "Remove this person's desk in the new company" },
                        "person_id": person,
                        "company_id": input["company_id"],
                        "assigned": assigned,
                    })
                }
                Target::User(user_id) => {
                    desks::check_staff_account(sql, scope, user_id, None).await?;
                    json!({
                        "summary": "Give this staff member a desk in the new company",
                        "user_id": user_id,
                        "company_id": input["company_id"],
                        "assigned": true,
                    })
                }
            };
            Ok(preview.into())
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
            let (company, target, assigned) = args(scope, input)?;
            let users = USERS.get().ok_or(Error::Internal)?;
            let path = match &target {
                Target::Person(person) => format!("/contacts/{person}"),
                Target::User(user) => format!("/users/{user}"),
            };
            let result = match target {
                Target::Person(person) => {
                    users
                        .set_desk_in(tx, scope, company, person, assigned)
                        .await?
                }
                Target::User(user_id) => {
                    users.set_staff_desk_in(tx, scope, company, user_id).await?
                }
            };
            let company_name: String = tx
                .sql()
                .query_one(
                    "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &company],
                )
                .await
                .map_err(Error::from)?
                .get(0);
            let mut result = result;
            result["company_name"] = json!(company_name);
            result["path"] = json!(path);
            Ok(result.into())
        })
    }
}

fn schema() -> Value {
    json!({
        "type": "object",
        "required": ["assigned"],
        "properties": {
            "company_id": {"type": "integer", "minimum": 1, "description": "Company to manage the desk in. Omit to use your current working company."},
            "person_id": crate::record_fields::PERSON_ID.input(json!({"minimum": 1})),
            "user_id": {"type": "integer", "minimum": 1, "description": "Staff account ID when assigning a desk without a pre-linked Person; provisions a fresh Person automatically. With tenant_id, an account without a Person can only be the owner account of your person's own sign-in, in the tenant's primary company."},
            "assigned": {"type": "boolean"}
        }
    })
}
fn output() -> Value {
    json!({"type": "object", "description": "The desk readback: person_id, company_id and company_name, assigned, user_id when the desk was assigned by account, and path to the Person or User page."})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.desks",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions {
    operations:&[
        Operation {key:"core.user.desk.list",title:"List staff and their desks",summary:"See who has a desk in which company, and which staff have none, for the tenant or one company. Check it before assigning a desk.",keywords:&["desk","desks","staff","company","access","who"],capability:crate::contributions::VIEW,input:desk_list::list_schema,output:desk_list::list_output,handler:Handler::Read(&desk_list::List),channels:Channels::Every,step_up:&[]},
        Operation {key:"core.user.desk.set",title:"Assign or remove a desk",summary:"Give a staff member a desk in an operating company (provisioning a fresh Person when user_id is supplied without one) or remove a desk. Needs permission to manage desks and reach the company; such a person may assign themselves, their first desk included, in a plan of its own.",keywords:&["desk","work","company","access"],capability:crate::DESK_MANAGE,input:schema,output,handler:Handler::SafeWrite(&Set),channels:Channels::Every,step_up:&[]}],guides:&[],
}) }
