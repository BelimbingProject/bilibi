//! A fresh disposable company, before approval-init.
use super::{check, ProofAuthority};
use crate::reference::{APPROVAL_CASE, STRICT_CASE};
use bilibi_base::agent_api::plans::{PlannedOperation, Plans};
use bilibi_database::{Change, Db, Error, MutationBoundary, Result};
use bilibi_module_registry::Services;
use bilibi_tenancy::{Authentication, Scope};
use bilibi_workflow::{ActionRequest, Engine};
use serde_json::json;

pub async fn run(db: &mut Db, services: &Services, engine: &Engine, scope: &Scope) -> Result<()> {
    let tenant = scope.tenant();
    let case = APPROVAL_CASE.key;
    let boundary = services.get::<MutationBoundary>("base/database.mutations")?;
    let client = db.get_mut().await?;
    let auth = services.get::<Authentication>("base/tenancy.authentication")?;
    let manager = auth
        .authenticate_session(&**client, tenant, 1, None, None, String::new())
        .await?;
    let job = auth
        .authenticate_job(&**client, tenant, manager.user(), Some(1))
        .await?;
    let viewer = auth.authenticate_job(&**client, tenant, 2, None).await?;
    let system = auth
        .for_principal(&**client, tenant, crate::reference::SYSTEM_PRINCIPAL)
        .await?;
    let install = "SELECT base_workflow_install_approval_policy($1,1,$2,'companies.update','Prior company rule',true)";
    let tx = client.transaction().await?;
    for (actor, who) in [
        (&manager, "the manager sees no rule before publication"),
        (&job, "the manager's job also sees no rule"),
    ] {
        let rule = engine
            .optional_approval_submission_policy_on(&tx, actor, case, 1)
            .await?;
        check(rule.is_none(), who)?;
    }
    for (actor, risk) in [
        (&viewer, "a viewer's job lacks submission permission"),
        (&system, "a system job cannot act as a submitter"),
    ] {
        let rule = engine
            .optional_approval_submission_policy_on(&tx, actor, case, 1)
            .await;
        check(matches!(rule, Err(Error::Forbidden)), risk)?;
    }
    tx.execute(
        "INSERT INTO workflow_reference_records(id,tenant_id) VALUES(22,$1),(23,$1)",
        &[&tenant],
    )
    .await?;
    tx.execute("INSERT INTO workflow_reference_approval_facts(record_id,tenant_id,company_id,prepared_by) VALUES(22,$1,1,1)", &[&tenant]).await?;
    tx.query_one(install, &[&tenant, &case]).await?;
    tx.query_one(install, &[&tenant, &case]).await?;
    tx.commit().await?;

    let mut tx = boundary
        .begin(client, job.mutation_context("reference.approval.submitted"))
        .await?;
    let job_rule = engine
        .optional_approval_submission_policy_on(tx.sql(), &job, case, 1)
        .await?;
    let submission = engine
        .submit_approval_in(&mut tx, &job, case, 22, "job:22", None)
        .await;
    check(
        matches!(submission, Err(Error::Forbidden)),
        "the job cannot submit work that needs approval",
    )?;
    tx.rollback().await?;

    let mut tx = boundary
        .begin(
            client,
            manager.mutation_context("reference.approval.submitted"),
        )
        .await?;
    let published = engine
        .approval_submission_policy_on(tx.sql(), &manager, case, 1)
        .await?;
    let id = published.0;
    check(
        job_rule == Some(published),
        "the job sees the same published rule as the manager",
    )?;
    let request = engine
        .submit_approval_in(&mut tx, &manager, case, 22, "optional:22", None)
        .await?;
    tx.commit().await?;
    db.release();
    let plans = services.get::<Plans>("base/agent_api.plans")?;
    let withdraw = PlannedOperation {
        key: APPROVAL_CASE.policy_contract.into(),
        input: json!({"company":1,"expected":id,"withdraw":true,"reason":"New requests no longer need approval"}),
    };
    plans
        .submit(db, scope, &ProofAuthority(scope.clone()), &withdraw)
        .await
        .map_err(|_| Error::Internal)?;
    let client = db.get_mut().await?;
    client.query_one(install, &[&tenant, &case]).await?;
    let row = client.query_one("SELECT count(*),bool_and(publisher IS NULL) FROM base_workflow_approval_policies WHERE tenant_id=$1 AND company_id=1 AND case_key=$2",&[&tenant,&case]).await?;
    check(
        row.get::<_, i64>(0) == 1 && row.get::<_, bool>(1),
        "one upgrade rule without a fictitious publisher",
    )?;

    let mut tx = boundary
        .begin(client, job.mutation_context("reference.finished"))
        .await?;
    let record = 23_i64;
    tx.sql().query_one("SELECT id FROM workflow_reference_records WHERE tenant_id=$1 AND id=$2 AND status='pending' FOR UPDATE",&[&tenant,&record]).await?;
    check(
        engine
            .optional_approval_submission_policy_on(tx.sql(), &job, case, 1)
            .await?
            .is_none(),
        "after withdrawal the job can finish new work directly",
    )?;
    check(
        matches!(
            engine
                .optional_approval_submission_policy_on(tx.sql(), &job, STRICT_CASE.key, 1)
                .await,
            Err(Error::NotFound)
        ),
        "mandatory cases refuse missing rules",
    )?;
    let finished_by = job.user();
    tx.mutate(move |sql| Box::pin(async move {
        sql.query_one("UPDATE workflow_reference_records SET status='finished',version=version+1 WHERE tenant_id=$1 AND id=$2 RETURNING id",&[&tenant,&record]).await?;
        Ok(((),vec![Change{kind:"reference.record".into(),id:record,old:json!({"status":"pending"}),new:json!({"status":"finished","finished_by":finished_by})}]))
    })).await?;
    tx.commit().await?;
    db.release();

    let item = engine.approval_detail(db, scope, request).await?;
    check(
        item.approval_reason_required && item.request.policy_id == id,
        "pending work keeps the original rule",
    )?;
    let mut tx = boundary
        .begin(
            db.get_mut().await?,
            job.mutation_context("reference.approval.control"),
        )
        .await?;
    let recall = engine
        .recall_approval_in(&mut tx, &job, request, item.request.version, "Revise")
        .await;
    check(
        matches!(recall, Err(Error::Forbidden)),
        "the submitter's job cannot recall a waiting request",
    )?;
    tx.rollback().await?;

    let mut vote = ActionRequest::new(
        APPROVAL_CASE.decisions[0].key,
        "optional:decide",
        item.subject_version,
    );
    vote.payload = json!({"request":request,"stage":"review","seat":"reviewer","version":item.request.version,"routing_version":item.request.routing_version,"approve":true,"reason":"Checked","input":{}});
    let reviewer_job = scope.clone().in_job();
    for (approve, risk) in [
        (true, "a reviewer's job cannot approve"),
        (false, "a reviewer's job cannot reject"),
    ] {
        let mut attempt = vote.clone();
        attempt.payload["approve"] = json!(approve);
        let decision = engine
            .execute_action(db, &reviewer_job, APPROVAL_CASE.subject, 22, attempt)
            .await;
        check(matches!(decision, Err(Error::Forbidden)), risk)?;
    }
    let result = engine
        .execute_action(db, scope, APPROVAL_CASE.subject, 22, vote)
        .await?;
    check(
        result.outcome == "approved",
        "the pending vote still applies the owner effect",
    )?;

    // Simulate a dangling pointer and a removed account in a disposable transaction only.
    let client = db.get_mut().await?;
    let sql = client.transaction().await?;
    sql.execute("INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) VALUES('workflow.approval.policy.reference.approval',$1,'company',1,'99999999',false)",&[&tenant]).await?;
    check(
        matches!(
            engine
                .optional_approval_submission_policy_on(&sql, &job, case, 1)
                .await,
            Err(Error::Invalid)
        ),
        "a broken pointer never permits completion",
    )?;
    sql.execute(
        "UPDATE users SET deleted_at=now() WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &job.user()],
    )
    .await?;
    check(
        matches!(
            engine
                .optional_approval_submission_policy_on(&sql, &job, case, 1)
                .await,
            Err(Error::Unauthorized)
        ),
        "a job cannot act after the submitter's account is removed",
    )?;
    sql.rollback().await?;
    Ok(())
}
