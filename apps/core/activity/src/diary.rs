//! One personal choice for diary checks, independent of activity record access.
use crate::{agent_operations::owner, Activities, VIEW};
use bilibi_agent_api::{
    invalid, Channels, Definitions, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_authz::authorize_proof;
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, ScopeKind, Setting, Target, Validator, ValueType};
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};

pub(crate) const KEY: &str = "core.activity.diary_sharing";
pub(crate) const SET: &str = "core.activity.set_diary_sharing";
pub(crate) const LEVELS: [(&str, &str); 3] = [
    ("Busy or free", "busy"),
    ("Title and time", "title"),
    ("Full details", "full"),
];
const OWN: Target = Target::User { company: None };

fn accepts(value: &Value) -> bool {
    LEVELS.iter().any(|(_, code)| value == *code)
}

inventory::submit! { Contribution::new(bilibi_settings::DEFINITIONS, KEY, Provenance { module: crate::MODULE, source: file!(), line: line!() }, &Setting::Definition(Definition {
    value_type: ValueType::String, scopes: &[ScopeKind::User], default: || json!("title"),
    nullable: false, encrypted: false, minimum: None, maximum: None, editor: None,
    validator: Some(Validator { accepts, message: "choose busy or free, title and time, or full details" }),
})) }

impl Activities {
    async fn diary_owner(&self, client: &dyn ReadClient, scope: &Scope) -> Result<Scope> {
        let scope = self.authentication.reprove(client, scope).await?;
        authorize_proof(client, &scope, VIEW).await?;
        if scope.impersonator().is_some() || scope.principal().is_some() {
            return Err(Error::Forbidden);
        }
        Ok(scope)
    }

    pub(crate) async fn diary_sharing(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Value> {
        let scope = self.diary_owner(client, scope).await?;
        Ok(self.settings.get(client, &scope, OWN, KEY).await?.value)
    }

    async fn set_diary_sharing(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        level: Value,
    ) -> Result<()> {
        let scope = self.diary_owner(tx.sql(), scope).await?;
        self.settings.put(tx, &scope, OWN, KEY, level).await
    }
}

struct Sharing;
impl ReadHandler for Sharing {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        _: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(
            async move { Ok(json!({"level":owner()?.diary_sharing(client, scope).await?}).into()) },
        )
    }
}

fn level(input: &Value) -> bilibi_agent_api::Result<Value> {
    if !accepts(&input["level"]) {
        return Err(invalid("level", "choose busy, title or full"));
    }
    Ok(input["level"].clone())
}

impl WriteHandler for Sharing {
    fn owner(&self) -> &'static str {
        crate::MODULE
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(
            "/settings/calendar-feed",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let before = owner()?.diary_sharing(client, scope).await?;
            Ok(json!({"before":before,"level":level(input)?}).into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let level = level(input)?;
            owner()?.set_diary_sharing(tx, scope, level.clone()).await?;
            Ok(json!({"level":level}).into())
        })
    }
}

fn choice() -> Value {
    json!({"type":"object","required":["level"],"properties":{"level":{"type":"string",
        "enum":LEVELS.map(|(_,code)|code),
        "description":"Busy or free, title and time (default), or full details for colleagues in the same company. Private activities only show as busy."}}})
}
inventory::submit! { Contribution::new(DEFINITIONS, "core/activity.diary", Provenance { module: crate::MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: KEY, title: "Read your diary sharing choice", summary: "See what colleagues can see when they check your availability.", keywords: &["calendar", "privacy"], capability: VIEW, input: || json!({"type":"object","properties":{}}), output: choice, handler: Handler::Read(&Sharing), channels: Channels::Every, step_up: &[] },
        Operation { key: SET, title: "Change diary sharing", summary: "Choose what colleagues see when they check your availability.", keywords: &["calendar", "privacy"], capability: VIEW, input: choice, output: choice, handler: Handler::SafeWrite(&Sharing), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[],
}) }
