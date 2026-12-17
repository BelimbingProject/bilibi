//! Desk operation contract.
use crate::{desks, UserService};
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

fn args(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<(i64, Target, bool)> {
    let company = bilibi_agent_api::work_company_id(scope, input)?;
    let assigned = input["assigned"]
        .as_bool()
        .ok_or_else(|| bilibi_agent_api::invalid("assigned", "must be true or false"))?;
    let person = input.get("person_id").filter(|v| !v.is_null());
    let user = input.get("user_id").filter(|v| !v.is_null());
    let target = match (person, user) {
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
    };
    Ok((company, target, assigned))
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
            "user_id": {"type": "integer", "minimum": 1, "description": "Staff account ID when assigning a desk without a pre-linked Person; provisions a fresh Person automatically."},
            "assigned": {"type": "boolean"}
        }
    })
}
fn output() -> Value {
    json!({"type": "object"})
}

inventory::submit! { Contribution::new(DEFINITIONS,"core/user.desks",Provenance{module:"core/user",source:file!(),line:line!()},&Definitions {
    operations:&[Operation {key:"core.user.desk.set",title:"Assign or remove a desk",summary:"Give a staff member a desk in an operating company (provisioning a fresh Person when user_id is supplied without one) or remove a desk. Needs permission to manage desks and reach the company; such a person may assign themselves.",keywords:&["desk","work","company","access"],capability:crate::DESK_MANAGE,input:schema,output,handler:Handler::SafeWrite(&Set),channels:Channels::Every,step_up:&[]}],guides:&[],
}) }
