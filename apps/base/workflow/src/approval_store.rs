//! Approval persistence and transactional continuation. Owner-first
//! Workflow lock order and human action replay contract.
mod eligibility;
mod reads;
mod recall_delegation;
pub use exceptions::{ApprovalException, ControlException};
use recall_delegation::recall_actor;
mod exceptions;
mod maintenance;
mod notify;
mod policy;
mod requester;

use crate::approval::*;
use crate::approval_reads::ITEM_SELECT;
use crate::{
    ActionRequest, ActionResult, ApprovalMode, ApprovalPolicy, ApprovalSeat, ApprovalSelector,
    ApprovalStage, Engine, Load, Operation, StartOptions,
};
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::{Channel, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio_postgres::{types::Json, Row, Transaction};

#[derive(Default)]
pub(crate) struct Services {
    bindings: Mutex<Bindings>,
    pub(crate) settings: Option<Arc<bilibi_settings::Settings>>,
    pub(crate) notices: Option<Arc<bilibi_notifications::NotificationBoundary>>,
    pub(crate) step_up: Option<Arc<bilibi_step_up::StepUp>>,
    pub(crate) email: Option<crate::approval_email::MailerServices>,
}
#[derive(Default)]
struct Bindings {
    closed: bool,
    cases: BTreeMap<&'static str, Arc<dyn ApprovalAdapter>>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRequest {
    controls: Option<Controls>,
    pub id: i64,
    pub company: i64,
    pub case: String,
    pub subject_type: String,
    pub subject_id: i64,
    pub revision: String,
    pub policy_id: i64,
    pub stages: Vec<ApprovalStage>,
    pub stage_index: usize,
    pub state: String,
    pub version: i64,
    pub routing_version: i64,
    pub initiator: i64,
    pub prior_request: Option<i64>,
    pub run_id: Option<i64>,
}
// Preserve owner floors independently of future code and policy changes.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Controls {
    distinct_stages: bool,
    approval_reason: bool,
    allow_preparer: bool,
    delegation: bool,
    forbid_impersonation: bool,
    step_up: Option<String>,
    reason_characters: usize,
    reason_bytes: usize,
}
impl Controls {
    fn from_case(case: &ApprovalCase) -> Self {
        Self {
            distinct_stages: case.distinct_stages,
            approval_reason: case.approval_reason,
            allow_preparer: case.allow_preparer,
            delegation: case.delegation,
            forbid_impersonation: case.forbid_impersonation,
            step_up: case.step_up.map(str::to_owned),
            reason_characters: case.reason_characters,
            reason_bytes: case.reason_bytes,
        }
    }
}
impl ApprovalRequest {
    pub(crate) fn decided(&self) -> bool {
        matches!(self.state.as_str(), "approved" | "rejected")
    }

    /// Whether one more approval ends the current stage after `completed` of them.
    fn ends_stage(&self, completed: usize) -> bool {
        self.stages.get(self.stage_index).is_some_and(|stage| {
            stage.mode == ApprovalMode::Any || completed + 1 == stage.seats.len()
        })
    }

    /// Whether one more approval approves the request.
    pub(crate) fn final_approval(&self, completed: usize) -> bool {
        self.ends_stage(completed) && self.stage_index + 1 == self.stages.len()
    }

    fn enforce(&self, mut case: ApprovalCase) -> Result<ApprovalCase> {
        // A pre-snapshot round must be recalled and resubmitted, never guessed.
        let saved = self.controls.as_ref().ok_or(Error::Conflict)?;
        if saved
            .step_up
            .as_deref()
            .is_some_and(|s| Some(s) != case.step_up)
        {
            return Err(Error::Conflict);
        }
        case.distinct_stages |= saved.distinct_stages;
        case.approval_reason |= saved.approval_reason;
        case.forbid_impersonation |= saved.forbid_impersonation;
        case.allow_preparer &= saved.allow_preparer;
        case.delegation &= saved.delegation;
        case.reason_characters = case.reason_characters.min(saved.reason_characters);
        case.reason_bytes = case.reason_bytes.min(saved.reason_bytes);
        Ok(case)
    }
}
pub(crate) fn request(row: &Row) -> Result<ApprovalRequest> {
    Ok(ApprovalRequest {
        controls: row
            .get::<_, Option<Value>>("controls")
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| Error::Invalid)?,
        id: row.get("id"),
        company: row.get("company_id"),
        case: row.get("case_key"),
        subject_type: row.get("subject_type"),
        subject_id: row.get("subject_id"),
        revision: row.get("revision"),
        policy_id: row.get("policy_id"),
        stages: serde_json::from_value(row.get("stages")).map_err(|_| Error::Invalid)?,
        stage_index: usize::try_from(row.get::<_, i32>("stage_index"))
            .map_err(|_| Error::Invalid)?,
        state: row.get("state"),
        version: row.get("version"),
        routing_version: row.get("routing_version"),
        initiator: row.get("initiator"),
        prior_request: row.get("prior_request"),
        run_id: row.get("run_id"),
    })
}
fn change(kind: &str, id: i64, new: Value) -> Change {
    Change {
        kind: kind.into(),
        id,
        old: json!({}),
        new,
    }
}
fn updated(kind: &str, id: i64, old: Value, new: Value) -> Change {
    Change {
        kind: kind.into(),
        id,
        old,
        new,
    }
}
fn policy_key(case: &str) -> String {
    format!("workflow.approval.policy.{case}")
}
/// A reviewed publication of one company's rules.
pub struct ApprovalPolicyChange<'a> {
    pub case: &'a str,
    pub company: i64,
    pub expected: Option<i64>,
    pub policy: ApprovalPolicy,
    pub reason: &'a str,
}
/// Temporary one-hop cover, with inclusive start and exclusive end in UTC.
pub struct ApprovalCover<'a> {
    pub case: &'a str,
    pub company: i64,
    pub delegate: i64,
    pub starts: &'a str,
    pub ends: &'a str,
    pub reason: &'a str,
}
struct Eligibility<'a> {
    case: &'a ApprovalCase,
    subject: &'a crate::Subject,
    facts: &'a ApprovalSubject,
    excluded: &'a ApprovalIdentities,
    escalated: bool,
    allow_preparer: bool,
}
struct RecipientContext<'a> {
    case: &'a ApprovalCase,
    subject: &'a crate::Subject,
    facts: &'a ApprovalSubject,
    saved: &'a ApprovalRequest,
    seat: &'a ApprovalSeat,
    selector: &'a ApprovalSelector,
    allow_preparer: bool,
    distinct_stages: bool,
}
impl Engine {
    pub(crate) fn with_approval_services(
        mut self,
        settings: Arc<bilibi_settings::Settings>,
        notices: Arc<bilibi_notifications::NotificationBoundary>,
        step_up: Arc<bilibi_step_up::StepUp>,
    ) -> Self {
        self.approval = Arc::new(Services {
            settings: Some(settings),
            notices: Some(notices),
            step_up: Some(step_up),
            ..Services::default()
        });
        self
    }
    pub(crate) fn with_approval_email(
        mut self,
        email: crate::approval_email::MailerServices,
    ) -> Self {
        if let Some(services) = Arc::get_mut(&mut self.approval) {
            services.email = Some(email);
        }
        self
    }
    /// Only the declared owner may bind its case, before readiness. No service
    /// lookup, Domain dependency or callback replacement is allowed at runtime.
    pub fn bind_approval_case(
        &self,
        owner: &'static str,
        key: &'static str,
        adapter: Arc<dyn ApprovalAdapter>,
    ) -> bilibi_module_registry::Result<()> {
        let mut bindings = self.approval.bindings.lock().map_err(|_| {
            bilibi_module_registry::RegistryError::Service("approval bindings poisoned".into())
        })?;
        if bindings.closed
            || !self
                .registry
                .approval_cases
                .get(key)
                .is_some_and(|(o, _)| *o == owner)
            || bindings.cases.contains_key(key)
        {
            return Err(bilibi_module_registry::RegistryError::Service(
                "foreign, late or duplicate approval binding".into(),
            ));
        }
        bindings.cases.insert(key, adapter);
        Ok(())
    }
    pub(crate) fn approval_ready(&self) -> bilibi_module_registry::Result<()> {
        let mut bindings = self.approval.bindings.lock().map_err(|_| {
            bilibi_module_registry::RegistryError::Service("approval bindings poisoned".into())
        })?;
        if self
            .registry
            .approval_cases
            .keys()
            .any(|k| !bindings.cases.contains_key(k))
        {
            return Err(bilibi_module_registry::RegistryError::Service(
                "missing approval adapter".into(),
            ));
        }
        bindings.closed = true;
        Ok(())
    }
    pub(crate) fn approval_case(&self, key: &str) -> Result<ApprovalCase> {
        self.registry
            .approval_cases
            .get(key)
            .map(|(_, c)| *c)
            .ok_or(Error::NotFound)
    }
    pub(crate) fn adapter(&self, key: &str) -> Result<Arc<dyn ApprovalAdapter>> {
        self.approval
            .bindings
            .lock()
            .map_err(|_| Error::Internal)?
            .cases
            .get(key)
            .cloned()
            .ok_or(Error::NotFound)
    }
    /// Owner submission uses the same transaction as its immutable revision.
    pub async fn submit_approval_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        case: &str,
        id: i64,
        key: &str,
        prior: Option<i64>,
    ) -> Result<i64> {
        let engine = self.clone();
        let scope = scope.clone();
        let case = case.to_owned();
        let key = key.to_owned();
        tx.coordinate(move |tx| Box::pin(async move {
            engine.writer(tx.context(),&scope,id)?; if !crate::process::text(&key) {return Err(Error::Invalid);}
            let scope=engine.live(tx.sql(),&scope).await?; let identities=engine.approval_identities(tx.sql(),&scope).await?;
            let declaration=engine.approval_case(&case)?; let owner=engine.registry.owned_subject(declaration.subject)?;
            let subject=engine.load(tx.sql(),&scope,owner,id,Load::Lock,Operation::ExecuteAction).await?;
            let adapter=engine.adapter(&case)?; let mut facts=adapter.inspect(tx.sql(),&scope,&subject,ApprovalAccess::Submit).await?; check_facts(&declaration,&facts)?;
            adapter.authorize_company(tx.sql(),&scope,facts.company,ApprovalAccess::Submit).await?;
            Self::policy_lock(tx.sql(),&scope,facts.company,&case,false).await?;
            for account in facts.preparers.accounts.clone() {
                match engine.account_ids(tx.sql(),&scope,account).await {
                    Ok(ids)=>facts.preparers.extend(&ids),
                    Err(Error::Unauthorized|Error::NotFound|Error::Forbidden)=>{},
                    Err(e)=>return Err(e),
                }
            }
            for account in facts.beneficiaries.accounts.clone() {facts.beneficiaries.extend(&engine.account_ids(tx.sql(),&scope,account).await?);}
            let (policy_id,policy)=engine.current_policy(tx.sql(),&scope,facts.company,&case).await?.ok_or(Error::NotFound)?;
            policy.validate(&declaration)?; let stages=policy.route(&facts.facts)?;
            if let Some(row)=tx.sql().query_opt("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND idempotency_key=$2 FOR UPDATE",&[&scope.tenant(),&key]).await? {
                let saved=request(&row)?;
                if saved.case!=case || saved.subject_id!=id || saved.revision!=facts.revision || saved.initiator!=scope.user() || saved.prior_request!=prior {return Err(Error::Conflict);}
                return Ok(saved.id);
            }
            if let Some(prior)=prior {
                let old=tx.sql().query_opt("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 FOR UPDATE",&[&scope.tenant(),&prior]).await?.ok_or(Error::NotFound)?;
                let old=request(&old)?;
                if old.case!=case || old.subject_id!=id || old.company!=facts.company || old.state=="approved" || old.revision==facts.revision {return Err(Error::Conflict);}
            }
            // The owner lock serializes submissions for this subject. Retire
            // every older waiting revision before publishing the replacement.
            let rows=tx.sql().query("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND case_key=$2 AND subject_type=$3 AND subject_id=$4 AND state='awaiting' AND revision<>$5 ORDER BY id FOR UPDATE",&[&scope.tenant(),&case,&declaration.subject,&id,&facts.revision]).await?;
            for row in rows {
                let old=request(&row)?;
                engine.lock_approval_run(tx.sql(),&scope,&old).await?;
                let retired_scope=scope.clone(); let retired=old.clone();
                tx.mutate(move |sql|Box::pin(async move {
                    sql.execute("UPDATE base_workflow_approval_requests SET state='superseded',version=version+1 WHERE tenant_id=$1 AND id=$2",&[&retired_scope.tenant(),&retired.id]).await?;
                    let mut changes=vec![updated("workflow.approval_request",retired.id,json!({"state":"awaiting","version":retired.version}),json!({"state":"superseded","version":retired.version+1}))];
                    event(sql,&retired_scope,retired.id,"superseded",json!({"reason":"Subject revision changed."}),&mut changes).await?;
                    Ok(((),changes))
                })).await?;
                engine.finish_approval_run_in(tx,&scope,&old,"superseded").await?;
            }
            let activation_facts=facts.clone();
            let activation_subject=subject.clone();
            let revision=facts.revision.clone();
            let policy_digest:String=tx.sql().query_one("SELECT digest FROM base_workflow_approval_policies WHERE tenant_id=$1 AND id=$2",&[&scope.tenant(),&policy_id]).await?.get(0);
            let insert_scope=scope.clone(); let insert_case=case.clone();
            let request_id=tx.mutate(move |sql|Box::pin(async move {
                let id:i64=sql.query_one("INSERT INTO base_workflow_approval_requests(tenant_id,company_id,case_key,subject_type,subject_id,revision,policy_id,facts,stages,initiator,prior_request,idempotency_key,controls) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING id",&[&insert_scope.tenant(),&facts.company,&insert_case,&declaration.subject,&id,&facts.revision,&policy_id,&serde_json::to_value(&facts.facts).map_err(|_|Error::Invalid)?,&serde_json::to_value(&stages).map_err(|_|Error::Invalid)?,&insert_scope.user(),&prior,&key,&json!(Controls::from_case(&declaration))]).await?.get(0);
                let mut participant_changes=Vec::new();
                for (role,ids) in [("preparer",&facts.preparers),("beneficiary",&facts.beneficiaries),("initiator",&identities)] { participants(sql,&insert_scope,id,role,ids,&mut participant_changes).await?; }
                let mut changes=vec![change("workflow.approval_request",id,json!({"case":insert_case,"subject_id":subject.id,"revision":facts.revision,"policy_id":policy_id,"prior_request":prior,"state":"awaiting"}))];
                changes.extend(participant_changes);
                event(sql,&insert_scope,id,"submitted",json!({"policy_id":policy_id,"preparer_count":facts.preparers.accounts.len(),"identity_digest":identity_digest(&facts.preparers)}),&mut changes).await?;
                Ok((id,changes))
            })).await?;
            let mut options=StartOptions::new(format!("approval:{request_id}")); options.input=json!({"approval_request":request_id,"revision":revision,"policy_digest":policy_digest});
            let run=engine.start_run_in(tx,&scope,declaration.process,declaration.subject,id,options).await?;
            let tenant=scope.tenant(); let run_id=run.id;
            tx.mutate(move |sql|Box::pin(async move { sql.execute("UPDATE base_workflow_approval_requests SET run_id=$3 WHERE tenant_id=$1 AND id=$2",&[&tenant,&request_id,&run_id]).await?;
                Ok(((),vec![updated("workflow.approval_request",request_id,json!({"run_id":null}),json!({"run_id":run_id}))])) })).await?;
            engine.notify_approval_stage_in(tx,&scope,&case,&activation_subject,&activation_facts,request_id).await?;
            Ok(request_id)
        })).await
    }
    /// The owner's check that a person typed the phrase naming what this
    /// approval deletes. Anyone else is told where the person does it.
    pub(crate) fn confirm_deletion(&self, scope: &Scope, request: i64, name: &str) -> Result<()> {
        scope
            .confirm_deletion(name)
            .map_err(|refusal| match refusal {
                bilibi_tenancy::DeletionRefusal::NotAPerson => self.needs_person(Some(request)),
                refusal => refusal.into(),
            })
    }
    /// Refuses an approval only a person can give, with the page to give it on.
    pub(crate) fn needs_person(&self, request: Option<i64>) -> Error {
        let origin = self
            .approval
            .email
            .as_ref()
            .map_or("", |email| email.origin.trim_end_matches('/'));
        let page = request.map_or(String::new(), |id| format!("/{id}"));
        Error::Refused(format!(
            "{} approve a permanent deletion. Ask them to open {origin}/workflow/approvals{page}, choose Approve and type the phrase shown there.",
            bilibi_tenancy::ONLY_A_PERSON
        ))
    }
    pub(crate) async fn execute_approval_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        case: ApprovalCase,
        id: i64,
        action_request: ActionRequest,
    ) -> Result<ActionResult> {
        let engine = self.clone();
        let scope = scope.clone();
        tx.coordinate(move |tx| Box::pin(async move {
            engine.writer(tx.context(),&scope,id)?; let scope=engine.live(tx.sql(),&scope).await?;
            let identities=engine.approval_identities(tx.sql(),&scope).await?;
            if case.forbid_impersonation && scope.impersonator().is_some() {return Err(Error::Forbidden);}
            let owner=engine.registry.owned_subject(case.subject)?;
            let subject=engine.load(tx.sql(),&scope,owner,id,Load::Lock,Operation::Read).await?;
            let action=engine.registry.human_actions(owner).find(|a|a.key==action_request.action_key).ok_or(Error::NotFound)?;
            action_request.validate(&action)?;
            bilibi_authz::authorize_key(tx.sql(),&scope,action.capability).await?;
            let adapter=engine.adapter(case.key)?; let admission=adapter.inspect(tx.sql(),&scope,&subject,ApprovalAccess::Read).await?;
            adapter.authorize_company(tx.sql(),&scope,admission.company,ApprovalAccess::Read).await?; check_facts(&case,&admission)?;
            Self::policy_lock(tx.sql(),&scope,admission.company,case.key,false).await?;
            if let Some(saved)=crate::runs::human::lock_request(tx.sql(),scope.tenant(),&action_request.idempotency_key).await? {
                let mut changes=Vec::new(); let result=engine.replay(&scope,owner,id,saved,&action_request,&mut changes)?;
                for change in changes {tx.record(change).await?;} return Ok(result);
            }
            owner.adapter.authorize(tx.sql(),&scope,&subject,Operation::ExecuteAction).await?;
            let mut facts=adapter.inspect(tx.sql(),&scope,&subject,ApprovalAccess::Decide).await?;
            engine.prove_subject_identities(tx.sql(),&scope,&mut facts).await?;
            adapter.authorize_company(tx.sql(),&scope,facts.company,ApprovalAccess::Decide).await?;
            check_facts(&case,&facts)?;
            if facts.company!=admission.company {return Err(Error::Conflict);}
            if subject.version!=action_request.expected_subject_version {return Err(Error::Conflict);}
            let vote:ApprovalVote=serde_json::from_value(action_request.payload.clone()).map_err(|_|Error::Invalid)?;
            let row=tx.sql().query_opt("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 FOR UPDATE",&[&scope.tenant(),&vote.request]).await?.ok_or(Error::NotFound)?;
            let saved=request(&row)?;
            let case=saved.enforce(case)?;
            if case.forbid_impersonation && scope.impersonator().is_some() {return Err(Error::Forbidden);}
            if saved.case!=case.key || saved.subject_type!=case.subject || saved.subject_id!=id || saved.company!=facts.company || saved.revision!=facts.revision
                || saved.state!="awaiting" || saved.version!=vote.version || saved.routing_version!=vote.routing_version {return Err(Error::Conflict);}
            let frozen_facts:Value=row.get("facts");
            if frozen_facts!=serde_json::to_value(&facts.facts).map_err(|_|Error::Invalid)? {return Err(Error::Conflict);}
            let stage=saved.stages.get(saved.stage_index).ok_or(Error::Invalid)?;
            let seat=stage.seats.iter().find(|s|s.key==vote.seat && stage.key==vote.stage && s.capability==action.capability).ok_or(Error::Forbidden)?;
            // Acquire run/work before reading requirements, and keep these locks
            // through owner effect, reducer and final aggregate completion.
            engine.lock_approval_run(tx.sql(),&scope,&saved).await?;
            let (control_id,policy)=engine.request_policy(tx.sql(),&scope,&saved,&case).await?;
            check_reason(&case,&vote.reason,!vote.approve || case.approval_reason || policy.approval_reason)?;
            let mut excluded=engine.excluded(tx.sql(),&scope,&saved).await?;
            excluded.extend(&facts.beneficiaries);
            let escalated:bool=tx.sql().query_one("SELECT EXISTS(SELECT 1 FROM base_workflow_approval_notices WHERE tenant_id=$1 AND request_id=$2 AND stage_key=$3 AND seat_key=$4 AND notice_key='escalated')",&[&scope.tenant(),&saved.id,&stage.key,&seat.key]).await?.get(0);
            let eligible=engine.eligible(tx.sql(),&scope,Eligibility{case:&case,subject:&subject,facts:&facts,excluded:&excluded,escalated,allow_preparer:policy.allow_preparer && case.allow_preparer},seat,&identities).await?.ok_or(Error::Forbidden)?;
            let prior=tx.sql().query("SELECT identities,stage_key,seat_key,reason,impersonator FROM base_workflow_approval_decisions WHERE tenant_id=$1 AND request_id=$2",&[&scope.tenant(),&saved.id]).await?;
            let completed=prior.iter().filter(|row|row.get::<_,String>(1)==stage.key).count();
            // Before the 2FA check, so a refusal here spends no code.
            if vote.approve {
                if saved.final_approval(completed) {
                    if let Some(block)=adapter.approval_blocked(tx.sql(),&scope,&facts).await? {return Err(block.refusal());}
                }
                if let Some(name)=adapter.permanent_deletion(case.key) {engine.confirm_deletion(&scope,saved.id,&name(&facts))?;}
            }
            if let Some(operation)=case.step_up {engine.approval.step_up.as_ref().ok_or(Error::Internal)?.require(&scope,operation,&format!("approval:{}",saved.id)).await?;}
            let mut decision_ids=identities.clone();
            if let Some((_,_,grantor))=eligible {decision_ids.extend(&engine.account_ids(tx.sql(),&scope,grantor).await?);}
            let exceptional = decision_ids.overlaps(&excluded);
            let mut exception_participants = excluded.clone();
            exception_participants.extend(&decision_ids);
            let control_reference = if exceptional {
                format!("approval-policy:{control_id}")
            } else { String::new() };
            let control_reason = if exceptional {
                tx.sql().query_one("SELECT reason FROM base_workflow_approval_policies WHERE tenant_id=$1 AND id=$2", &[&scope.tenant(), &control_id]).await?.get::<_,String>(0)
            } else { String::new() };
            for row in &prior {
                let previous:ApprovalIdentities=serde_json::from_value(row.get(0)).map_err(|_|Error::Invalid)?;
                let same_stage=row.get::<_,String>(1)==stage.key;
                if same_stage && row.get::<_,String>(2)==seat.key {return Err(Error::Conflict);}
                if (same_stage || policy.distinct_stages || case.distinct_stages) && previous.overlaps(&decision_ids) {return Err(Error::Forbidden);}
            }
            let terminal=if !vote.approve {Some(ApprovalOutcome::Rejected)} else if saved.final_approval(completed) {Some(ApprovalOutcome::Approved)} else {None};
            if terminal==Some(ApprovalOutcome::Approved) {
                let mut excluded=engine.excluded(tx.sql(),&scope,&saved).await?; excluded.extend(&facts.beneficiaries);
                for (i,row) in prior.iter().enumerate() {
                    if case.forbid_impersonation && row.get::<_,Option<i64>>(4).is_some() {return Err(Error::Forbidden);}
                    check_reason(&case,&row.get::<_,String>(3),case.approval_reason || policy.approval_reason)?;
                    let identities:ApprovalIdentities=serde_json::from_value(row.get(0)).map_err(|_|Error::Invalid)?;
                    if !(policy.allow_preparer && case.allow_preparer) && excluded.overlaps(&identities) {return Err(Error::Forbidden);}
                    if case.distinct_stages || policy.distinct_stages {
                        for earlier in &prior[..i] {
                            let ids:ApprovalIdentities=serde_json::from_value(earlier.get(0)).map_err(|_|Error::Invalid)?;
                            if ids.overlaps(&identities) {return Err(Error::Forbidden);}
                        }
                    }
                    adapter.validate_saved(tx.sql(),&scope,&subject,&identities).await?;
                }
                adapter.validate_saved(tx.sql(),&scope,&subject,&decision_ids).await?;
            }
            // Reserve through the same human-action idempotency namespace.
            let hash=crate::intent::digest(&crate::intent::Intent{subject_type:owner.key,subject_id:id,actor_type:"user",actor_id:scope.user(),action_key:action.key,process_run_id:None,work_item_id:None,payload:&action_request.payload});
            let reserve_scope=scope.clone(); let reserve_request=action_request.clone();
            let action_id=tx.mutate(move |sql| Box::pin(async move {
                let action_id:i64=sql.query_one("INSERT INTO base_workflow_human_action_requests(tenant_id,idempotency_key,intent_hash,action_key,subject_type,subject_id,actor_type,actor_id) VALUES($1,$2,$3,$4,$5,$6,'user',$7) RETURNING id",&[&reserve_scope.tenant(),&reserve_request.idempotency_key,&hash,&action.key,&owner.key,&id,&reserve_scope.user()]).await?.get(0);
                Ok((action_id,vec![change("workflow.human_action_request",action_id,json!({"action_key":action.key,"subject_id":id,"reserved":true}))]))
            })).await?;
            if let Some(outcome)=terminal { adapter.apply_in(tx,&scope,&subject,outcome,vote.reason.trim(),&vote.input).await?; }
            let next_stage=if vote.approve && saved.ends_stage(completed) {saved.stage_index+1} else {saved.stage_index};
            let outcome=terminal.map_or("awaiting",ApprovalOutcome::as_str).to_owned();
            let output=json!({"request":saved.id,"state":outcome,"version":saved.version+1});
            let result=ActionResult{request_id:action_id,action_key:action.key.into(),outcome:outcome.clone(),output:output.clone(),result_ref:Some(format!("approval:{}",saved.id)),process_run_id:None,work_item_id:None,replayed:false};
            let result_json=serde_json::to_value(&result).map_err(|_|Error::Invalid)?;
            let decision_trace=tx.context().trace_id.clone();
            let closed_unused=stage.mode==ApprovalMode::Any && vote.approve;
            let decide_scope=scope.clone(); let saved_clone=saved.clone(); let decision_ids_copy=decision_ids.clone(); let vote_copy=vote.clone();
            tx.mutate(move |sql| Box::pin(async move {
                let (delegation_id,delegation_version,grantor)=eligible.map_or((None,None,None),|(id,v,g)|(Some(id),Some(v),Some(g)));
                let decision:i64=sql.query_one("INSERT INTO base_workflow_approval_decisions(tenant_id,request_id,stage_key,seat_key,outcome,reason,owner_input,actor,impersonator,identities,delegation_id,delegation_version,grantor,agent_connection,trace_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15) RETURNING id",&[&decide_scope.tenant(),&saved_clone.id,&vote_copy.stage,&vote_copy.seat,&if vote_copy.approve{"approved"}else{"rejected"},&vote_copy.reason.trim(),&vote_copy.input,&decide_scope.user(),&decide_scope.impersonator().map(|i|i.user()),&json!(decision_ids_copy),&delegation_id,&delegation_version,&grantor,&decide_scope.agent().map(|a|a.connection()),&decision_trace]).await?.get(0);
                sql.execute("UPDATE base_workflow_approval_requests SET state=$3,version=version+1,stage_index=$4,activated_at=CASE WHEN stage_index<>$4 THEN now() ELSE activated_at END WHERE tenant_id=$1 AND id=$2",&[&decide_scope.tenant(),&saved_clone.id,&outcome,&(next_stage as i32)]).await?;
                sql.execute("UPDATE base_workflow_human_action_requests SET result=$3,completed_at=now(),updated_at=now() WHERE tenant_id=$1 AND id=$2",&[&decide_scope.tenant(),&action_id,&result_json]).await?;
                let mut changes=vec![change("workflow.approval_decision",decision,json!({"request":saved_clone.id,"stage":vote_copy.stage,"seat":vote_copy.seat,"outcome":outcome,"reason":vote_copy.reason,"identities":decision_ids_copy,"grantor":grantor})),updated("workflow.approval_request",saved_clone.id,json!({"state":saved_clone.state,"version":saved_clone.version,"stage_index":saved_clone.stage_index}),json!({"state":outcome,"version":saved_clone.version+1,"stage_index":next_stage})),updated("workflow.human_action_request",action_id,json!({"reserved":true}),json!({"completed":true}))];
                if exceptional {
                    let exception:i64=sql.query_one("INSERT INTO base_workflow_control_exceptions(tenant_id,company_id,case_key,subject_type,subject_id,revision,request_id,decision_id,kind,control_reference,reason,participants,actor,impersonator,agent_connection,trace_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,'same_person',$9,$10,$11,$12,$13,$14,$15) RETURNING id", &[&decide_scope.tenant(),&saved_clone.company,&saved_clone.case,&saved_clone.subject_type,&saved_clone.subject_id,&saved_clone.revision,&saved_clone.id,&decision,&control_reference,&control_reason,&json!(exception_participants),&decide_scope.user(),&decide_scope.impersonator().map(|p|p.user()),&decide_scope.agent().map(|a|a.connection()),&decision_trace]).await?.get(0);
                    changes.push(change("workflow.control_exception",exception,json!({"request":saved_clone.id,"decision":decision,"kind":"same_person","control_reference":control_reference,"reason":control_reason,"participants":exception_participants})));
                }
                event(sql,&decide_scope,saved_clone.id,"decision",json!({"decision":decision,"state":outcome,"stage":vote_copy.stage,"seat":vote_copy.seat,"reason":vote_copy.reason,"identities":decision_ids_copy,"grantor":grantor,"agent_connection":decide_scope.agent().map(|a|a.connection()),"closed_unused":closed_unused}),&mut changes).await?;
                Ok(((),changes))
            })).await?;
            if let Some(outcome)=terminal {
                engine.finish_approval_run_in(tx,&scope,&saved,outcome.as_str()).await?;
                if !adapter.already_notifies_requester(&facts, saved.initiator) && adapter.may_tell_requester(tx.sql(),&scope,&subject,saved.initiator).await? {
                    let decision = if vote.approve { "Approved" } else { "Rejected" };
                    engine.tell_requester(tx, &scope, saved.initiator, decision, &facts.label, &facts.url).await?;
                }
            }
            else if next_stage!=saved.stage_index {engine.notify_approval_stage_in(tx,&scope,case.key,&subject,&facts,saved.id).await?;}
            engine.approval.notices.as_ref().ok_or(Error::Internal)?.todos_changed(tx, &scope)?;
            Ok(result)
        })).await
    }
}
fn identity_digest(ids: &ApprovalIdentities) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(serde_json::to_vec(ids).expect("identity sets serialize"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
async fn participants(
    sql: &Transaction<'_>,
    scope: &Scope,
    request: i64,
    role: &str,
    ids: &ApprovalIdentities,
    changes: &mut Vec<Change>,
) -> Result<()> {
    for (kind, values) in [("account", &ids.accounts), ("person", &ids.people)] {
        for id in values {
            sql.execute("INSERT INTO base_workflow_approval_participants(tenant_id,request_id,kind,identity_id,role) VALUES($1,$2,$3,$4,$5)",&[&scope.tenant(),&request,&kind,id,&role]).await?;
            changes.push(change(
                "workflow.approval_participant",
                request,
                json!({"role":role,"kind":kind,"identity":id}),
            ));
        }
    }
    Ok(())
}
async fn event(
    sql: &Transaction<'_>,
    scope: &Scope,
    request: i64,
    event: &str,
    mut detail: Value,
    changes: &mut Vec<Change>,
) -> Result<()> {
    if let Some(agent) = scope.agent() {
        detail["agent_connection"] = json!(agent.connection());
        detail["agent_handle"] = json!(agent.handle());
    }
    let id:i64=sql.query_one("INSERT INTO base_workflow_approval_events(tenant_id,request_id,event,actor,impersonator,detail) VALUES($1,$2,$3,$4,$5,$6) RETURNING id",&[&scope.tenant(),&request,&event,&scope.user(),&scope.impersonator().map(|i|i.user()),&detail]).await?.get(0);
    changes.push(change(
        "workflow.approval_event",
        id,
        json!({"request":request,"event":event,"detail":detail}),
    ));
    Ok(())
}

inventory::submit! {bilibi_module_registry::Ready{module:"base/workflow",check:|services|services.get::<Engine>("base/workflow.engine")?.approval_ready()}}
inventory::submit! {bilibi_module_registry::Contribution::new(bilibi_settings::DEFINITIONS,"workflow.approval.policy.*",bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&bilibi_settings::Setting::RuntimeClaim)}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalItem {
    pub request: ApprovalRequest,
    pub label: String,
    pub summary: Vec<crate::ApprovalSummary>,
    pub approval_reason_required: bool,
    pub owner_url: String,
    pub subject_version: i64,
    #[serde(skip)]
    pub(crate) amount: Option<bilibi_notifications::TodoAmount>,
    #[serde(skip)]
    pub(crate) waiting_label: Option<String>,
    #[serde(skip)]
    pub(crate) warning: Option<String>,
    /// What approving deletes for good; a person types its name to approve.
    #[serde(skip)]
    pub(crate) deletes: Option<String>,
    /// Why this person cannot approve; they can still reject.
    #[serde(skip)]
    pub(crate) blocked: Option<crate::ApprovalBlock>,
    pub submitted_at: String,
    #[serde(skip)]
    pub(crate) stage_started_at: String,
    pub due_at: Option<String>,
    pub seats: Vec<String>,
    pub covering_for: Option<i64>,
}
#[derive(Clone, Debug, Default)]
pub struct ApprovalQuery {
    pub limit: i64,
    pub after: Option<crate::PendingCursor>,
    pub company: Option<i64>,
    pub case: Option<String>,
    pub overdue: bool,
}
#[derive(Clone, Debug)]
pub struct ApprovalPage {
    pub entries: Vec<ApprovalItem>,
    pub next_cursor: Option<crate::PendingCursor>,
}
/// The rejection that closed a request, read for the approval page's top notice.
#[derive(Clone, Debug)]
pub(crate) struct ApprovalRejection {
    pub actor: i64,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalHistory {
    #[serde(skip)]
    pub can_recall: bool,
    pub policy: ApprovalPolicy,
    pub policy_version: i64,
    pub policy_digest: String,
    pub policy_reason: String,
    pub owner_url: String,
    pub label: String,
    pub summary: Vec<crate::ApprovalSummary>,
    #[serde(skip)]
    pub(crate) page_facts: Vec<crate::ApprovalSummary>,
    #[serde(skip)]
    pub(crate) page_sections: Vec<crate::ApprovalPageSection>,
    #[serde(skip)]
    pub(crate) rejection: Option<ApprovalRejection>,
    #[serde(skip)]
    pub(crate) replaced_by: Option<i64>,
    #[serde(skip)]
    pub(crate) deletion: Option<crate::DeletionProgress>,
    pub request: ApprovalRequest,
    pub events: Vec<Value>,
    pub next_cursor: Option<i64>,
}

#[derive(Deserialize)]
struct PriorDecision {
    seat_key: String,
    stage_key: String,
    identities: ApprovalIdentities,
}

pub(crate) struct WaitingSubject<'a> {
    pub kind: &'a str,
    pub subject: &'a crate::Subject,
    pub counts_only: bool,
}
