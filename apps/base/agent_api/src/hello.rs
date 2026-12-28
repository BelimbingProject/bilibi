//! The connection check every agent door answers.
use bilibi_database::Db;
use bilibi_party_ids::OrganisationId;
use bilibi_system_instance::Instance;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

/// The longest message `hello` echoes.
pub const HELLO_MESSAGE_LIMIT: usize = 200;
/// What `hello` answers at every agent door (`/mcp` tool, `GET
/// /api/v1/hello`, the CLI): the caller's message, which Bilibi this is,
/// the active working context (`tenant_id`, `tenant_name`, and `work_company_id` when a
/// working company is active on the scope), and for an agent connection the live AI Connect permission
/// and role cap, and the installation's operation limit per plan
/// (`plan_max_operations`), so a caller can chunk a batch before sending it.
/// [`crate::plans::Plans::hello`] adds the day, the person's name, the installed
/// modules and the company's name and currency.
/// It needs no capability, so a working call
/// proves the transport and the session; a later refusal of a business
/// operation is then a permission answer. `None` when the message is longer
/// than [`HELLO_MESSAGE_LIMIT`] characters.
pub fn hello(instance: &Instance, scope: Option<&Scope>, message: Option<&str>) -> Option<Value> {
    let work_company_id = scope
        .and_then(Scope::current_company)
        .map(OrganisationId::get);
    with_work_company(instance, scope, work_company_id, message)
}

pub(crate) fn with_work_company(
    instance: &Instance,
    scope: Option<&Scope>,
    work_company_id: Option<i64>,
    message: Option<&str>,
) -> Option<Value> {
    let message = message.unwrap_or("hello");
    (message.chars().count() <= HELLO_MESSAGE_LIMIT).then(|| {
        let mut body = json!({
            "message": message,
            "server_name": instance.server_name(),
        });
        if let Some(scope) = scope {
            body["tenant_id"] = json!(scope.tenant());
            body["tenant_name"] = json!(scope.tenant_name);
            if let Some(agent) = scope.agent() {
                body["permission"] = json!(agent.permission().code());
                body["permission_label"] = json!(agent.permission().label());
                body["permission_cap"] = json!(agent.permission_cap().code());
                body["permission_cap_label"] = json!(agent.permission_cap().label());
                body["settings_url"] = json!(crate::settings_url(instance));
            }
        }
        if let Some(withheld) = scope.and_then(Scope::withheld_company) {
            body[crate::mcp::COMPANY_LEFT_OUT_FIELD] = crate::mcp::company_left_out(withheld);
        }
        if let Some(company) = work_company_id {
            body["work_company_id"] = json!(company);
        }
        body
    })
}

impl crate::plans::Plans {
    /// Answer the connection check (`hello`) for an agent door, resolving a
    /// deskless agent connection's sole active operating company when its role
    /// reaches exactly one, without mutating `Scope::current_company` or
    /// requiring any capability.
    pub async fn hello(
        &self,
        db: &Db,
        scope: &Scope,
        message: Option<&str>,
    ) -> crate::Result<Option<Value>> {
        if message.unwrap_or("hello").chars().count() > HELLO_MESSAGE_LIMIT {
            return Ok(None);
        }
        let instance = self.instance(db).await?;
        let work_company_id = if let Some(company) = scope.current_company() {
            Some(company.get())
        } else if scope.agent().is_some() && scope.setup_operator().is_none() {
            let client = db.get().await.map_err(bilibi_database::Error::from)?;
            crate::plan_work_company::resolve_hello_work_company_id(
                &self.registry,
                &self.parties,
                &**client,
                scope,
            )
            .await?
        } else {
            None
        };
        let Some(mut body) = hello(&instance, Some(scope), message) else {
            return Ok(None);
        };
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let company = work_company_id.and_then(|id| OrganisationId::new(id).ok());
        let today = bilibi_datetime::company_today(&**client, scope, company).await?;
        body["today"] = json!(today.to_string());
        body["weekday"] = json!(today.strftime("%A").to_string());
        body["user_name"] = json!(scope.user_name);
        body["modules"] = json!(self.registry.modules);
        if let Some(id) = company {
            let name_field = if scope.current_company().is_some() {
                "work_company_name"
            } else {
                body["suggested_company_id"] = json!(id.get());
                "suggested_company_name"
            };
            if let Some(named) = self.parties.organisation_name(&**client, scope, id).await? {
                body[name_field] = json!(named.name);
            }
            if self.registry.modules.contains(&"core/currency") {
                body["currency"] = self
                    .settings
                    .get(
                        &**client,
                        scope,
                        bilibi_settings::Target::Company(id),
                        "currency.base",
                    )
                    .await?
                    .value;
            }
        }
        body["plan_max_operations"] =
            json!(crate::plans::max_operations(&self.settings, &**client).await?);
        Ok(Some(body))
    }
}
