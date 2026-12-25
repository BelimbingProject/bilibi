//! Company-setting operation contracts (`base.settings_editor.company.*`).
//!
//! Platform operators with `base.settings.global.manage` and `base.settings.company.manage`
//! can list, set and restore any non-image company-scoped editable setting allowed by its
//! `editor.capability`. Staff without `base.settings.global.manage` can list, set
//! and restore only settings whose owning module declared `.manage_capability(...)`
//! and where Core Company's `authorize_work_target` (`PartyProofs::work_target`)
//! proves both an explicit desk and a live grant of that capability in the target
//! company. Secrets remain masked on read and write-only on `/system/settings`.
use crate::{
    access,
    agent::{core, limits, present, shown, source},
    form, COMPANY_MANAGE, COMPANY_SECRET_CHANGE, GLOBAL_MANAGE,
};
use bilibi_agent_api::{
    json::Output, Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS, SIGNED_IN,
};
use bilibi_authz::{authorize_company_proof, authorize_operator, effective_grants_in_company};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{Definition, Editor, ScopeKind, Target};
use bilibi_tenancy::{NamedOrganisation, Scope};
use serde_json::{json, Value};
use std::{collections::BTreeSet, future::Future, pin::Pin};
use tokio_postgres::GenericClient;

pub const COMPANY_LIST: &str = "base.settings_editor.company.list";
pub const COMPANY_SET: &str = "base.settings_editor.company.set";
pub const COMPANY_RESTORE: &str = "base.settings_editor.company.restore";

const ARCHIVED_REFUSAL: &str =
    "This company is archived and read-only, so its settings were not changed.";

struct Field {
    key: &'static str,
    module: &'static str,
    definition: &'static Definition,
    editor: &'static Editor,
    manage_capability: Option<&'static str>,
}

enum AccessMode {
    Operator {
        company: NamedOrganisation,
        capabilities: BTreeSet<&'static str>,
    },
    Delegated {
        company: NamedOrganisation,
        proved: BTreeSet<&'static str>,
    },
}

impl AccessMode {
    fn company(&self) -> &NamedOrganisation {
        match self {
            Self::Operator { company, .. } | Self::Delegated { company, .. } => company,
        }
    }

    fn admits(&self, field: &Field) -> bool {
        match self {
            Self::Operator { capabilities, .. } => field
                .editor
                .capability
                .is_none_or(|capability| capabilities.contains(capability)),
            Self::Delegated { proved, .. } => field.manage_capability.is_some_and(|manage| {
                proved.contains(manage)
                    && field
                        .editor
                        .capability
                        .is_none_or(|capability| proved.contains(capability))
            }),
        }
    }
}

fn requested_company(scope: &Scope, input: &Value) -> bilibi_agent_api::Result<OrganisationId> {
    if let Some(raw) = input.get("company_id").filter(|value| !value.is_null()) {
        let id = raw
            .as_i64()
            .and_then(|id| OrganisationId::new(id).ok())
            .ok_or_else(|| {
                bilibi_agent_api::invalid("company_id", "Must be a positive company ID.")
            })?;
        return Ok(id);
    }
    bilibi_agent_api::default_company(scope)?.ok_or_else(|| {
        bilibi_agent_api::invalid(
            "company_id",
            "You have no desk. Pass company_id, or ask your administrator for a desk.",
        )
    })
}

async fn authorize_company_read(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: OrganisationId,
) -> bilibi_agent_api::Result<AccessMode> {
    let core = core()?;
    if access::is_operator_manager(sql, scope).await? {
        authorize_operator(sql, scope, GLOBAL_MANAGE).await?;
        let company = core
            .parties
            .organisation_target(sql, scope, company_id, COMPANY_MANAGE)
            .await?;
        let capabilities = effective_grants_in_company(sql, scope, Some(company_id.get()))
            .await?
            .allowed;
        return Ok(AccessMode::Operator {
            company,
            capabilities,
        });
    }
    let (company, proved) =
        access::prove_delegated_company(sql, &core.settings, &core.parties, scope, company_id)
            .await?;
    Ok(AccessMode::Delegated { company, proved })
}

async fn authorize_company_write(
    sql: &(impl GenericClient + Sync),
    scope: &Scope,
    company_id: OrganisationId,
) -> bilibi_agent_api::Result<AccessMode> {
    let mode = authorize_company_read(sql, scope, company_id).await?;
    match core()?.parties.organisation(sql, scope, company_id).await {
        Ok(_) => Ok(mode),
        Err(Error::Forbidden) => Err(bilibi_agent_api::invalid("company_id", ARCHIVED_REFUSAL)),
        Err(error) => Err(error.into()),
    }
}

fn lookup_field(key: &str) -> bilibi_agent_api::Result<Field> {
    let core = core()?;
    let owned = core
        .settings
        .definitions()
        .lookup(key)
        .map_err(|_| AgentError::NotFound)?;
    if owned.pattern != key || owned.pattern.contains('*') {
        return Err(AgentError::NotFound);
    }
    let Some(definition) = owned.setting.definition() else {
        return Err(AgentError::NotFound);
    };
    if !definition.scopes.contains(&ScopeKind::Company) {
        return Err(Error::Forbidden.into());
    }
    let editor = definition.editor.as_ref().ok_or(Error::Forbidden)?;
    if core.images.contains_key(owned.pattern) {
        return Err(bilibi_agent_api::invalid(
            "key",
            "Image settings are operator-only; use base.settings_editor.image.set or base.settings_editor.image.remove.",
        ));
    }
    Ok(Field {
        key: owned.pattern,
        module: owned.owner,
        definition,
        editor,
        manage_capability: owned.setting.manage_capability(),
    })
}

fn visible_fields(
    mode: &AccessMode,
    module_filter: Option<&str>,
) -> bilibi_agent_api::Result<Vec<Field>> {
    let core = core()?;
    let mut fields = Vec::new();
    for owned in core.settings.definitions().all() {
        if owned.pattern.contains('*') || core.images.contains_key(owned.pattern) {
            continue;
        }
        if module_filter.is_some_and(|wanted| !wanted.is_empty() && owned.owner != wanted) {
            continue;
        }
        let Some(definition) = owned.setting.definition() else {
            continue;
        };
        if !definition.scopes.contains(&ScopeKind::Company) {
            continue;
        }
        let Some(editor) = definition.editor.as_ref() else {
            continue;
        };
        let candidate = Field {
            key: owned.pattern,
            module: owned.owner,
            definition,
            editor,
            manage_capability: owned.setting.manage_capability(),
        };
        if mode.admits(&candidate) {
            fields.push(candidate);
        }
    }
    Ok(fields)
}

fn setting_json(field: &Field, resolved: &bilibi_settings::Resolved) -> Value {
    json!({
        "key": field.key,
        "module": field.module,
        "group": field.editor.group,
        "label": field.editor.label,
        "help": field.editor.help,
        "limits": limits(field.definition),
        "set_supported": Change::Set.check_supported(field).is_ok(),
        "value": shown(field.definition, &resolved.value),
        "source": source(resolved.source.map(|scope| scope.kind)),
        "set_for_company": resolved.overridden,
        "secret": field.definition.encrypted,
        "secret_is_set": field.definition.encrypted && (resolved.source.is_some() || present(&resolved.value)),
    })
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "base/settings_editor"
    }

    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = requested_company(scope, input)?;
            let sql = client.sql_client().await?;
            let mode = authorize_company_read(sql, scope, company_id).await?;
            let module = input.get("module").and_then(Value::as_str);
            let fields = visible_fields(&mode, module)?;
            let keys: Vec<&str> = fields.iter().map(|field| field.key).collect();
            let mut resolved = core()?
                .settings
                .resolve_masked(client, scope, Target::Company(company_id), &keys)
                .await?;
            let settings = fields
                .iter()
                .filter_map(|field| {
                    resolved
                        .remove(field.key)
                        .map(|value| setting_json(field, &value))
                })
                .collect::<Vec<_>>();
            let company = mode.company();
            Ok(Output::from(json!({
                "company_id": company.id.get(),
                "company": company.name,
                "company_archived": company.archived,
                "settings": settings,
            })))
        })
    }
}

enum Change {
    Set,
    Restore,
}

impl Change {
    fn check_supported(&self, field: &Field) -> bilibi_agent_api::Result<()> {
        if matches!(self, Self::Set) && field.definition.encrypted {
            return Err(bilibi_agent_api::invalid(
                "key",
                "Enter this encrypted value in System Settings (/system/settings) so it is never echoed in an agent plan.",
            ));
        }
        Ok(())
    }

    async fn review(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        company: &NamedOrganisation,
        field: &Field,
        input: &Value,
    ) -> bilibi_agent_api::Result<(Value, Option<Value>)> {
        self.check_supported(field)?;
        let core = core()?;
        let mut current = core
            .settings
            .resolve_masked(client, scope, Target::Company(company.id), &[field.key])
            .await?;
        let current = current.remove(field.key).ok_or(Error::Internal)?;
        let (action, next, next_source, changes) = match self {
            Self::Set => {
                let value = form::cast(
                    input["value"].as_str().unwrap_or_default(),
                    field.definition,
                )
                .map_err(|message| bilibi_agent_api::invalid("value", message))?;
                let changes = !current.overridden || current.value != value;
                ("set", value, "company", changes)
            }
            Self::Restore => {
                let mut inherited = core
                    .settings
                    .resolve_masked(client, scope, Target::Tenant, &[field.key])
                    .await?;
                let inherited = inherited.remove(field.key).ok_or(Error::Internal)?;
                let next_source = source(inherited.source.map(|scope| scope.kind));
                ("restore", inherited.value, next_source, current.overridden)
            }
        };
        let summary = if changes {
            match self {
                Self::Set => format!("Set {} for {}", field.editor.label, company.name),
                Self::Restore => format!(
                    "Restore {} for {} to its inherited value from {next_source}",
                    field.editor.label, company.name
                ),
            }
        } else {
            format!("No change to {} for {}", field.editor.label, company.name)
        };
        let review = json!({
            "action": action,
            "company_id": company.id.get(),
            "company": company.name,
            "key": field.key,
            "module": field.module,
            "setting": field.editor.label,
            "secret": field.definition.encrypted,
            "value_before": shown(field.definition, &current.value),
            "source_before": source(current.source.map(|scope| scope.kind)),
            "value_after": shown(field.definition, &next),
            "source_after": next_source,
            "will_change": changes,
            "summary": summary,
        });
        let value_to_set = (matches!(self, Self::Set) && changes).then_some(next);
        Ok((review, value_to_set))
    }

    async fn protect(
        &self,
        scope: &Scope,
        company_id: OrganisationId,
        field: &Field,
    ) -> bilibi_agent_api::Result<()> {
        let core = core()?;
        if field.definition.encrypted {
            core.step_up
                .require(
                    scope,
                    COMPANY_SECRET_CHANGE,
                    &format!("company-setting:{}:{}", company_id.get(), field.key),
                )
                .await?;
        }
        if let Some(guard) = core.step_up.guarding_setting(field.key) {
            core.step_up
                .require(
                    scope,
                    guard.operation.key,
                    &format!("setting:{}", field.key),
                )
                .await?;
        }
        Ok(())
    }
}

impl WriteHandler for Change {
    fn owner(&self) -> &'static str {
        "base/settings_editor"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/companies/{id}",
            "/company_id",
        ))
    }
    fn check_review_draft<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        review_schema: &'a mut Value,
    ) -> Pin<Box<dyn Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut schema = match self {
                Self::Set => set_input(),
                Self::Restore => restore_input(),
            };
            schema["required"] = json!([]);
            bilibi_agent_api::schema::validate(&schema, input).map_err(|_| {
                bilibi_agent_api::invalid(
                    "input",
                    "Use only the declared fields and types for this operation.",
                )
            })?;
            let Some(company_id) = input
                .get("company_id")
                .and_then(Value::as_i64)
                .and_then(|id| OrganisationId::new(id).ok())
                .or_else(|| scope.current_company())
            else {
                if matches!(self, Self::Set) {
                    let key = input["key"].as_str().unwrap_or_default();
                    if !key.is_empty() || input.get("value").is_some() {
                        let field = lookup_field(key)?;
                        self.check_supported(&field)?;
                    }
                    if review_schema["properties"]["key"]["enum"].is_null() {
                        review_schema["properties"]["key"]["enum"] = json!([]);
                    }
                    review_schema["properties"]["value"]["x-bilibi-review-requires-choice"] =
                        json!("key");
                }
                return Ok(());
            };
            let sql = client.sql_client().await?;
            let mode = authorize_company_write(sql, scope, company_id).await?;
            if matches!(self, Self::Restore) {
                return Ok(());
            }
            let key = input["key"].as_str().unwrap_or_default();
            if !key.is_empty() || input.get("value").is_some() {
                let field = lookup_field(key)?;
                if !mode.admits(&field) {
                    return Err(Error::Forbidden.into());
                }
                self.check_supported(&field)?;
            }
            let mut keys: BTreeSet<String> = review_schema["properties"]["key"]["enum"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            for field in visible_fields(&mode, None)? {
                if !field.definition.encrypted {
                    keys.insert(field.key.to_owned());
                }
            }
            review_schema["properties"]["key"]["enum"] =
                json!(keys.into_iter().collect::<Vec<_>>());
            review_schema["properties"]["value"]["x-bilibi-review-requires-choice"] = json!("key");
            Ok(())
        })
    }

    fn scrub_input(&self, input: &mut Value) {
        if matches!(self, Self::Set) {
            crate::agent::scrub_secret_value(core().ok().map(|c| c.settings.as_ref()), input);
        }
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = requested_company(scope, input)?;
            let sql = client.sql_client().await?;
            let mode = authorize_company_write(sql, scope, company_id).await?;
            let field = lookup_field(input["key"].as_str().unwrap_or_default())?;
            if !mode.admits(&field) {
                return Err(Error::Forbidden.into());
            }
            let (review, _) = self
                .review(client, scope, mode.company(), &field, input)
                .await?;
            Ok(Output::from(review))
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let company_id = requested_company(scope, input)?;
            let mode = authorize_company_write(tx.sql(), scope, company_id).await?;
            let field = lookup_field(input["key"].as_str().unwrap_or_default())?;
            if !mode.admits(&field) {
                return Err(Error::Forbidden.into());
            }
            if let AccessMode::Operator { .. } = &mode {
                if let Some(capability) = field.editor.capability {
                    authorize_company_proof(tx.sql(), scope, company_id.get(), capability).await?;
                }
            }
            let (review, value_to_set) = self
                .review(tx.sql(), scope, mode.company(), &field, input)
                .await?;
            self.protect(scope, company_id, &field).await?;
            let core = core()?;
            match self {
                Self::Set => {
                    if let Some(value) = value_to_set {
                        core.settings
                            .put(tx, scope, Target::Company(company_id), field.key, value)
                            .await?;
                    }
                }
                Self::Restore => {
                    core.settings
                        .delete(tx, scope, Target::Company(company_id), field.key)
                        .await?;
                }
            }
            Ok(Output::from(review))
        })
    }
}

fn list_input() -> Value {
    json!({"type":"object","properties":{
        "company_id":{"type":"integer","minimum":1,"description":"Target company ID; defaults to the session's current workplace when omitted."},
        "module":{"type":"string","maxLength":255,"description":"Optional owning module ID filter (for example finance/einvoice)."}
    }})
}

fn restore_input() -> Value {
    json!({"type":"object","required":["key"],"properties":{
        "company_id":{"type":"integer","minimum":1,"description":"Target company ID; defaults to the session's current workplace when omitted."},
        "key":{"type":"string","maxLength":255,"description":"Exact key from base.settings_editor.company.list"}
    }})
}

fn set_input() -> Value {
    json!({"type":"object","required":["key","value"],"properties":{
        "company_id":{"type":"integer","minimum":1,"description":"Target company ID; defaults to the session's current workplace when omitted."},
        "key":{"type":"string","maxLength":255,"description":"Exact key from base.settings_editor.company.list"},
        "value":{"type":"string","maxLength":1048576,"description":"The new non-secret value. Use true or false for yes/no, a decimal for a number, and JSON for an object or list. Plain text is used as written."}
    }})
}

fn list_output() -> Value {
    json!({"type":"object","description":"Company settings the caller may manage for the target company, with module, label, help, value limits, whether Set is supported, effective value, source and whether this company set an override. Secret values are null; only whether one is set is returned."})
}

fn change_output() -> Value {
    json!({"type":"object","description":"The target company, setting, source before and after, whether it changes, and a plain review summary. Secret values are always null."})
}

static LIST: List = List;
static SET: Change = Change::Set;
static RESTORE: Change = Change::Restore;

inventory::submit! { Contribution::new(DEFINITIONS, "base/settings_editor.company", Provenance { module: "base/settings_editor", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key:COMPANY_LIST, title:"List company settings", summary:"List company-scoped settings you may manage for a company, with the effective value and whether it comes from this company, this tenant, the installation or the declared default. Secret values are never returned.", keywords:&["settings","configuration","company","inherited","default","secret"], capability:SIGNED_IN, input:list_input, output:list_output, handler:Handler::Read(&LIST), channels:Channels::Every, step_up:&[] },
        Operation { key:COMPANY_SET, title:"Set a company setting", summary:"Review and set one non-secret company-scoped setting you may manage for a company. Enter encrypted values in System Settings.", keywords:&["settings","configuration","company","set","secret"], capability:SIGNED_IN, input:set_input, output:change_output, handler:Handler::SafeWrite(&SET), channels:Channels::Every, step_up:&[] },
        Operation { key:COMPANY_RESTORE, title:"Restore an inherited company setting", summary:"Review and remove one company's override of a company-scoped setting you may manage, so it follows the tenant, installation or declared default again. Secret values are never returned.", keywords:&["settings","configuration","company","restore","inherit","default"], capability:SIGNED_IN, input:restore_input, output:change_output, handler:Handler::SafeWrite(&RESTORE), channels:Channels::Every, step_up:&[COMPANY_SECRET_CHANGE] },
    ],
    guides: &[],
}) }
