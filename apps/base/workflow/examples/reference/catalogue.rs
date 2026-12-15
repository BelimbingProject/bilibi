//! The reference subject's step catalogue (ADR 44): one kind for every setting
//! type and path shape the editor draws, and the owner rules that let a tenant
//! edit `reference.record` processes.
use bilibi_database::Result;
use bilibi_module_registry::{Contribution as Registration, Provenance};
use bilibi_tenancy::Scope;
use bilibi_workflow::{
    weighted_paths, Contribution, Document, DocumentStep, OwnerFuture, Plain, Problem,
    ProcessOwner, ProcessRules, StepField, StepFieldKind, StepKind, StepOutcome, StepRules,
    Terminal, CONTRIBUTIONS,
};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tokio_postgres::Transaction;

const SUBJECT: &str = "reference.record";
const MANAGE: &str = "workflow.definition.manage";

struct Branch;
impl StepRules for Branch {
    fn outcomes(&self, _: &Map<String, Value>) -> Vec<StepOutcome> {
        vec![
            StepOutcome::new("met", "If met"),
            StepOutcome::new("otherwise", "Otherwise"),
        ]
    }
}

struct Split;
impl StepRules for Split {
    fn outcomes(&self, settings: &Map<String, Value>) -> Vec<StepOutcome> {
        settings
            .get("paths")
            .and_then(weighted_paths)
            .unwrap_or_default()
            .into_iter()
            .map(|path| StepOutcome::new(path.key, format!("For {}", path.name)))
            .collect()
    }
}

const fn kind(
    key: &'static str,
    label: &'static str,
    summary: &'static str,
    executor: &'static str,
    fields: &'static [StepField],
    rules: &'static dyn StepRules,
) -> StepKind {
    StepKind {
        key,
        subject: SUBJECT,
        label,
        summary,
        executor,
        capability: MANAGE,
        sensitive: false,
        guidance: &[],
        fields,
        rules,
    }
}

static FETCH: StepKind = kind(
    "extensions.workflow_reference.fetch",
    "Fetch source",
    "Read the record's source.",
    "reference.fetch",
    &[
        StepField::new("source", "Source", StepFieldKind::Text { max: 80 }).optional(),
        StepField::new(
            "batch",
            "Batch size",
            StepFieldKind::Number { min: 1, max: 1000 },
        )
        .optional(),
    ],
    &Plain,
);
static RENDER: StepKind = kind(
    "extensions.workflow_reference.render",
    "Render",
    "Make the document.",
    "reference.render",
    &[
        StepField::new(
            "format",
            "Format",
            StepFieldKind::Choice(&[("pdf", "PDF"), ("html", "Web page")]),
        )
        .optional(),
        StepField::new(
            "timeout",
            "Time limit",
            StepFieldKind::Duration {
                max_minutes: 30 * 24 * 60,
            },
        )
        .optional(),
    ],
    &Plain,
);
/// Sends outside, so publishing a definition that has it asks for 2FA.
static PUBLISH: StepKind = StepKind {
    sensitive: true,
    ..kind(
        "extensions.workflow_reference.publish",
        "Publish",
        "Send the document to its readers.",
        "reference.publish",
        &[StepField::new(
            "record",
            "Reference record",
            StepFieldKind::Record { source: "record" },
        )
        .optional()],
        &Plain,
    )
};
static NOTIFY: StepKind = kind(
    "extensions.workflow_reference.notify",
    "Notify",
    "Tell the owner.",
    "reference.notify",
    &[],
    &Plain,
);
static BRANCH: StepKind = kind(
    "extensions.workflow_reference.branch",
    "Check",
    "Take one of two paths.",
    "reference.branch",
    &[StepField::new(
        "of",
        "Check the result of",
        StepFieldKind::Step {
            kinds: &["extensions.workflow_reference.fetch"],
        },
    )],
    &Branch,
);
static SPLIT: StepKind = kind(
    "extensions.workflow_reference.split",
    "Split",
    "Share records between paths.",
    "reference.split",
    &[StepField::new(
        "paths",
        "Paths",
        StepFieldKind::Weighted { min: 2, max: 3 },
    )],
    &Split,
);
static EXIT: StepKind = kind(
    "extensions.workflow_reference.exit",
    "End",
    "End the process here.",
    "reference.exit",
    &[],
    &Terminal,
);

struct Rules;
impl ProcessRules for Rules {
    fn check<'a>(
        &'a self,
        _: &'a Transaction<'_>,
        _: &'a Scope,
        document: &'a Document,
    ) -> OwnerFuture<'a, Vec<Problem>> {
        Box::pin(async move {
            let splits: Vec<&DocumentStep> = document
                .steps
                .iter()
                .filter(|step| step.kind == SPLIT.key)
                .collect();
            Ok(splits
                .iter()
                .skip(1)
                .map(|step| Problem::new("A process can split only once.").step(&step.key))
                .collect())
        })
    }
    fn records<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        _: &'a str,
    ) -> OwnerFuture<'a, Vec<(i64, String)>> {
        Box::pin(async move { records(sql, scope, None).await })
    }
    fn names<'a>(
        &'a self,
        sql: &'a Transaction<'_>,
        scope: &'a Scope,
        _: &'a str,
        ids: &'a [i64],
    ) -> OwnerFuture<'a, BTreeMap<i64, String>> {
        Box::pin(async move { Ok(records(sql, scope, Some(ids)).await?.into_iter().collect()) })
    }
}

async fn records(
    sql: &Transaction<'_>,
    scope: &Scope,
    ids: Option<&[i64]>,
) -> Result<Vec<(i64, String)>> {
    bilibi_authz::authorize_key(sql, scope, "companies.view").await?;
    Ok(sql
        .query(
            "SELECT id FROM workflow_reference_records WHERE tenant_id=$1 AND ($2::bigint[] IS NULL OR id=ANY($2)) ORDER BY id LIMIT 200",
            &[&scope.tenant(), &ids],
        )
        .await?
        .iter()
        .map(|row| {
            let id: i64 = row.get(0);
            (id, format!("Reference record {id}"))
        })
        .collect())
}

macro_rules! register {($id:literal,$value:expr)=>{inventory::submit! { Registration::new(CONTRIBUTIONS,$id,Provenance {module:"extensions/workflow_reference",source:file!(),line:line!()},&$value) }};}
register!("reference.step.fetch", Contribution::StepKind(&FETCH));
register!("reference.step.render", Contribution::StepKind(&RENDER));
register!("reference.step.publish", Contribution::StepKind(&PUBLISH));
register!("reference.step.notify", Contribution::StepKind(&NOTIFY));
register!("reference.step.branch", Contribution::StepKind(&BRANCH));
register!("reference.step.split", Contribution::StepKind(&SPLIT));
register!("reference.step.exit", Contribution::StepKind(&EXIT));
register!(
    "reference.process-owner",
    Contribution::ProcessOwner(&ProcessOwner {
        subject: SUBJECT,
        max_steps: 20,
        rules: &Rules,
        adapter: Some(&super::OWNER),
    })
);
