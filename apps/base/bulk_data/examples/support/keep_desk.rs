//! A shared Do not contact list whose owner checks a registration at the
//! starter's desk. The walkthrough staff role can read registrations only at Y.
use super::{
    create_input, obj_output, plan_commit, require, settle_import, BulkData, Change, Channels,
    Contribution, Db, Definitions, Error, Failure, Field, FieldType, GridContribution, Handler,
    Import, MutationTransaction, Operation, OperationClient, OperationFuture, Plans, Provenance,
    RecordType, Scope, Source, TableDecl, WriteHandler, DEFINITIONS, MODULE, RECORD_TYPES,
    VIEW_CAP,
};
use bilibi_bulk_data::{Format, KeepDesk, RunState, UploadOptions, KEEP_DESK};
use serde_json::{json, Value};

const TYPE: &str = "reference/deskless_adr19.suppressions";
pub(super) const IMPORT: &str = "reference.suppression.import";
const CREATE: &str = "reference.deskless_adr19.suppress";

bilibi_grid::contribute!(
    "reference/deskless_adr19",
    "reference.deskless_adr19.suppressions",
    &GridContribution {
        record_fields: &[],
        tables: &[TableDecl::new(
            "reference_suppressions",
            "Do not contact",
            IMPORT,
            Source::tenant("SELECT id,registration FROM reference_suppressions WHERE tenant_id=$1"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).non_personal(),
                Field::new("registration", "Registration", FieldType::String).non_personal(),
            ],
        )
        .label_field("registration")],
        links: &[],
    }
);

inventory::submit! { Contribution::new(RECORD_TYPES, TYPE, fixture_provenance!(), &RecordType {
    label: "Do not contact", table: "reference_suppressions", path: None, id: "id",
    import: Some(Import { capability: IMPORT, create: CREATE, duplicates: None, references: &[] }),
    export: None, bulk_update: None,
}) }
inventory::submit! { Contribution::new(KEEP_DESK, TYPE, fixture_provenance!(), &KeepDesk) }

inventory::submit! { Contribution::new(DEFINITIONS, "reference/deskless_adr19.suppress", fixture_provenance!(), &Definitions {
    operations: &[Operation {
        key: CREATE, title: "Stop contact", summary: "Add a registration to Do not contact.",
        keywords: &["registration"], capability: IMPORT, input: create_input, output: obj_output,
        handler: Handler::SafeWrite(&Suppress), channels: Channels::Every, step_up: &[],
    }],
    guides: &[],
}) }

struct Suppress;
impl WriteHandler for Suppress {
    fn owner(&self) -> &'static str {
        MODULE
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_proof(client, scope, VIEW_CAP).await?;
            let desk = scope.current_company().ok_or(Error::Forbidden)?.get();
            Ok(json!({"desk":desk,"registration":input["code"]}).into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(tx.sql(), scope, IMPORT).await?;
            bilibi_authz::authorize_key(tx.sql(), scope, VIEW_CAP).await?;
            let desk = scope.current_company().ok_or(Error::Forbidden)?.get();
            let tenant = scope.tenant();
            let code = input["code"].as_str().ok_or(Error::Invalid)?.to_owned();
            let id = tx
                .mutate(move |sql| {
                    Box::pin(async move {
                        let id: i64 = sql
                            .query_opt(
                                "INSERT INTO reference_suppressions(tenant_id,desk,registration)
                                 SELECT tenant_id,company_id,code FROM reference_deskless_items
                                 WHERE tenant_id=$1 AND company_id=$2 AND code=$3 RETURNING id",
                                &[&tenant, &desk, &code],
                            )
                            .await?
                            .ok_or(Error::NotFound)?
                            .get(0);
                        Ok((
                            id,
                            vec![Change {
                                kind: "reference/deskless_adr19.suppression".into(),
                                id,
                                old: Value::Null,
                                new: json!({"desk":desk,"registration":code}),
                            }],
                        ))
                    })
                })
                .await?;
            Ok(json!({"id":id}).into())
        })
    }
}

pub(super) async fn queue(
    plans: &Plans,
    db: &mut Db,
    scope: &Scope,
    binding: &str,
    code: &str,
) -> Result<i64, Failure> {
    let result = plan_commit(
        plans,
        db,
        scope,
        binding,
        "base.bulk_data.import.load",
        json!({"record_type":TYPE,"columns":["code"],"rows":[[code]]}),
    )
    .await
    .map_err(|err| format!("Do not contact import refused: {err}"))?;
    result["id"]
        .as_i64()
        .ok_or_else(|| "missing import id".into())
}

pub(super) async fn start_and_continue(
    plans: &Plans,
    bulk: &BulkData,
    db: &mut Db,
    at_x: &Scope,
    at_y: &Scope,
    binding: &str,
) -> Result<i64, Failure> {
    let named = plan_commit(
        plans,
        db,
        at_x,
        binding,
        "base.bulk_data.import.load",
        json!({"record_type":TYPE,"company_id":2,"columns":["code"],"rows":[["ITEM-Y"]]}),
    )
    .await;
    require(
        named.is_err_and(|problem| problem["fields"]["company_id"].is_array()),
        "a shared fast load refuses a named company",
    )?;

    let draft = bulk
        .upload_raw(
            db,
            at_x,
            UploadOptions {
                record_type: TYPE,
                format: Format::Csv,
                file_name: "registrations.csv",
                start_immediately: false,
                dry_run: false,
                duplicates: None,
                source_key: None,
                company: None,
            },
            b"code\nITEM-Y\n",
            None,
        )
        .await??;
    require(draft.company == 1, "the draft file is stored at X")?;
    let started = plan_commit(
        plans, db, at_y, binding, "base.bulk_data.import.start",
        json!({"run_id":draft.id,"version":draft.version,"mapping":{"fields":[{"field":"code","column":"code"}]}}),
    ).await.map_err(|problem| format!("starting the import at Y failed: {problem}"))?;
    let version = started["version"]
        .as_i64()
        .ok_or("missing import version")?;
    pause_and_continue(
        plans,
        db,
        (at_y, binding),
        (at_x, binding),
        draft.id,
        version,
    )
    .await?;
    Ok(draft.id)
}

pub(super) async fn pause_and_continue(
    plans: &Plans,
    db: &mut Db,
    starter: (&Scope, &str),
    continuer: (&Scope, &str),
    run_id: i64,
    version: i64,
) -> Result<(), Failure> {
    let paused = plan_commit(
        plans,
        db,
        starter.0,
        starter.1,
        "base.bulk_data.import.pause",
        json!({"run_id":run_id,"version":version}),
    )
    .await
    .map_err(|problem| format!("pausing the import failed: {problem}"))?;
    plan_commit(
        plans,
        db,
        continuer.0,
        continuer.1,
        "base.bulk_data.import.resume",
        json!({"run_id":run_id,"version":paused["version"]}),
    )
    .await
    .map_err(|problem| format!("continuing the import failed: {problem}"))?;
    Ok(())
}

pub(super) async fn check(
    db: &Db,
    bulk: &BulkData,
    deskless: &Scope,
    allowed: i64,
    revoked: i64,
    started_deskless: i64,
) -> Result<(), Failure> {
    let run = settle_import(db, bulk, deskless, allowed).await?;
    require(
        run.state == RunState::Completed && run.run.create == 1,
        "deskless reader sees the completed tenant-wide import",
    )?;
    let stopped = settle_import(db, bulk, deskless, revoked).await?;
    require(
        stopped.stopped && stopped.run.done() == 0,
        "losing desk X stopped the shared import before any row ran",
    )?;
    let deskless_run = settle_import(db, bulk, deskless, started_deskless).await?;
    require(
        deskless_run.state == RunState::Completed
            && deskless_run.run.error == 1
            && deskless_run.run.create == 0,
        "continuing from Y leaves the deskless import unable to look up a registration at Y",
    )?;
    let rows = db
        .get()
        .await?
        .query(
            "SELECT desk,registration FROM reference_suppressions WHERE tenant_id=$1",
            &[&deskless.tenant()],
        )
        .await?;
    require(
        rows.len() == 1 && rows[0].get::<_, i64>(0) == 2 && rows[0].get::<_, String>(1) == "ITEM-Y",
        "the shared import used desk Y for its restricted lookup",
    )
}
