//! A walkthrough-only owner. Its preview reads the current hourly rate, but
//! the write requires the exact rate and revision the person reviewed.
use bilibi_base::{
    agent_api::{
        Channels, Definitions, Handler, Operation, OperationClient, OperationFuture, WriteHandler,
        DEFINITIONS,
    },
    authz::authorize_key,
    module_registry::{Contribution, Provenance},
};
use bilibi_database::{Change, Error, MutationTransaction};
use bilibi_tenancy::Scope;
use bilibi_walkthrough_fixture::inventory;
use serde_json::{json, Value};

pub(super) const KEY: &str = "base.agent_api.walkthrough.rate";
const CAPABILITY: &str = "base.agent-api.reference.update";
struct Rate;

impl WriteHandler for Rate {
    fn owner(&self) -> &'static str {
        "base/agent_api"
    }

    fn review_binding(&self) -> Option<&'static str> {
        Some("expected")
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let row = client
                .query_opt(
                    "SELECT value,version FROM base_agent_api_reference WHERE tenant_id=$1",
                    &[&scope.tenant()],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let rate: i64 = row.get(0);
            let version: i64 = row.get(1);
            Ok(json!({"current_rate":rate,"new_rate":input["rate"],
                "expected":{"rate":rate,"version":version}})
            .into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            authorize_key(tx.sql(), scope, CAPABILITY).await?;
            let rate = input["rate"].as_i64().ok_or(Error::Invalid)?;
            let old = input["expected"]["rate"].as_i64().ok_or(Error::Conflict)?;
            let version = input["expected"]["version"]
                .as_i64()
                .ok_or(Error::Conflict)?;
            let tenant = scope.tenant();
            let result = tx.mutate(move |sql| Box::pin(async move {
                let updated = sql.execute(
                    "UPDATE base_agent_api_reference SET value=$2,version=version+1 WHERE tenant_id=$1 AND value=$3 AND version=$4",
                    &[&tenant, &rate, &old, &version],
                ).await?;
                if updated != 1 {
                    return Err(Error::Conflict);
                }
                let new = json!({"rate":rate,"version":version+1});
                Ok((new.clone(), vec![Change {
                    kind:"base/agent_api.reference".into(), id:tenant,
                    old:json!({"rate":old,"version":version}), new,
                }]))
            })).await?;
            Ok(result.into())
        })
    }
}

inventory::submit! {
    Contribution::new(DEFINITIONS, "agent-api.walkthrough-rate",
        Provenance {module: "base/agent_api",source:file!(),line:line!()}, &Definitions {
            operations: &[Operation {
                key: KEY, title: "Change hourly rate", summary: "Review a change to the hourly rate",
                keywords: &["hourly", "rate"], capability: CAPABILITY,
                input: || json!({"type":"object","required":["rate"],"properties":{
                    "rate":{"type":"integer","minimum":1,"maximum":100},
                    "expected":{"type":"object","required":["rate","version"],"properties":{
                        "rate":{"type":"integer"},"version":{"type":"integer"}
                    }}
                }}),
                output: || json!({"type":"object"}), handler: Handler::SafeWrite(&Rate),
                channels: Channels::Every, step_up: &[],
            }],
            guides: &[],
        })
}
