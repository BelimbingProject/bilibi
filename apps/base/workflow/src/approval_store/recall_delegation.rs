//! Recalling a request, and delegating approvals.
use super::*;

impl Engine {
    pub async fn recall_approval_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        reason: &str,
    ) -> Result<()> {
        let engine = self.clone();
        let scope = scope.clone();
        let reason = reason.trim().to_owned();
        tx.coordinate(move |tx|Box::pin(async move {
            engine.writer(tx.context(),&scope,id)?;let scope=engine.live(tx.sql(),&scope).await?;engine.approval_identities(tx.sql(),&scope).await?;
            let candidate=tx.sql().query_opt("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2",&[&scope.tenant(),&id]).await?.ok_or(Error::NotFound)?;
            let candidate=request(&candidate)?;let case=engine.approval_case(&candidate.case)?;check_reason(&case,&reason,true)?;
            bilibi_authz::authorize_key(tx.sql(),&scope,case.recall_capability).await?;
            let subject=engine.load(tx.sql(),&scope,engine.registry.owned_subject(case.subject)?,candidate.subject_id,Load::Lock,Operation::ExecuteAction).await?;
            let adapter=engine.adapter(case.key)?;let facts=adapter.inspect(tx.sql(),&scope,&subject,ApprovalAccess::Recall).await?;
            Self::policy_lock(tx.sql(),&scope,candidate.company,case.key,false).await?;
            let row=tx.sql().query_one("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 FOR UPDATE",&[&scope.tenant(),&id]).await?;
            let saved=request(&row)?;
            if saved.state!="awaiting" || saved.version!=version || !recall_actor(tx.sql(),&scope,&saved,adapter.as_ref()).await? || saved.revision!=facts.revision || saved.company!=facts.company {return Err(Error::Conflict);}
            engine.lock_approval_run(tx.sql(),&scope,&saved).await?;
            adapter.apply_in(tx,&scope,&subject,ApprovalOutcome::Recalled,&reason,&json!({})).await?;
            let recall_scope=scope.clone();
            tx.mutate(move |sql|Box::pin(async move {
                sql.execute("UPDATE base_workflow_approval_requests SET state='recalled',version=version+1 WHERE tenant_id=$1 AND id=$2",&[&recall_scope.tenant(),&id]).await?;
                let mut changes=vec![updated("workflow.approval_request",id,json!({"state":"awaiting","version":version}),json!({"state":"recalled","version":version+1}))];event(sql,&recall_scope,id,"recalled",json!({"reason":reason}),&mut changes).await?;Ok(((),changes))
            })).await?;
            engine.finish_approval_run_in(tx,&scope,&saved,ApprovalOutcome::Recalled.as_str()).await
        })).await
    }
    /// One-hop cover. Both people must remain independently eligible at vote
    /// time; this never grants a capability or company reach.
    pub async fn delegate_approvals_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        cover: ApprovalCover<'_>,
    ) -> Result<i64> {
        let ApprovalCover {
            case,
            company,
            delegate,
            starts,
            ends,
            reason,
        } = cover;
        let engine = self.clone();
        let scope = scope.clone();
        let case = case.to_owned();
        let starts = starts.to_owned();
        let ends = ends.to_owned();
        let reason = reason.trim().to_owned();
        tx.coordinate(move |tx|Box::pin(async move {
            engine.writer(tx.context(),&scope,company)?;let scope=engine.live(tx.sql(),&scope).await?;
            let ids=engine.approval_identities(tx.sql(),&scope).await?;let declaration=engine.approval_case(&case)?;
            bilibi_authz::authorize_key(tx.sql(),&scope,declaration.delegation_capability).await?;
            if !declaration.delegation || scope.impersonator().is_some() {return Err(Error::Forbidden);}
            check_reason(&declaration,&reason,true)?;
            let target=engine.account_ids(tx.sql(),&scope,delegate).await?;if target.overlaps(&ids) {return Err(Error::Forbidden);}
            let identity=engine.authentication.account_identity(tx.sql(),&scope,delegate).await?;
            if !engine.adapter(&case)?.cover_candidate(tx.sql(),&scope,company,delegate,&identity).await? {return Err(Error::Forbidden);}
            engine.adapter(&case)?.authorize_company(tx.sql(),&scope,company,ApprovalAccess::Delegate).await?;
            let start:jiff::Timestamp=starts.parse().map_err(|_|Error::Invalid)?;let end:jiff::Timestamp=ends.parse().map_err(|_|Error::Invalid)?;
            if end<=start || end<=jiff::Timestamp::now() {return Err(Error::Invalid);}
            let tenant=scope.tenant();let grantor=scope.user();
            // Serialize all case/company cover changes, including first insert.
            Self::policy_lock(tx.sql(),&scope,company,&case,true).await?;
            if tx.sql().query_one("SELECT EXISTS(SELECT 1 FROM base_workflow_approval_delegations WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 AND revoked_at IS NULL AND ends_at>now() AND (delegate=$4 OR grantor=$5))",&[&tenant,&company,&case,&grantor,&delegate]).await?.get::<_,bool>(0) {return Err(Error::Conflict);}
            let effective=bilibi_authz::effective_capabilities_of(tx.sql(),&scope,delegate).await?;
            let own=bilibi_authz::effective_capabilities(tx.sql(),&scope).await?;
            if !declaration.decisions.iter().any(|a|own.contains(a.capability) && effective.allowed.contains(a.capability)) {return Err(Error::Forbidden);}
            tx.mutate(move |sql|Box::pin(async move {
                let id:i64=sql.query_one("INSERT INTO base_workflow_approval_delegations(tenant_id,company_id,case_key,grantor,delegate,issuer,starts_at,ends_at,reason) VALUES($1,$2,$3,$4,$5,$4,$6::text::timestamptz,$7::text::timestamptz,$8) RETURNING id",&[&tenant,&company,&case,&grantor,&delegate,&starts,&ends,&reason]).await?.get(0);
                let event:i64=sql.query_one("INSERT INTO base_workflow_approval_delegation_events(tenant_id,delegation_id,event,actor,detail) VALUES($1,$2,'created',$3,$4) RETURNING id",&[&tenant,&id,&grantor,&json!({"grantor":grantor,"delegate":delegate,"starts":starts,"ends":ends,"reason":reason})]).await?.get(0);
                Ok((id,vec![change("workflow.approval_delegation",id,json!({"grantor":grantor,"delegate":delegate,"reason":reason})),change("workflow.approval_delegation_event",event,json!({"delegation":id,"event":"created"}))]))
            })).await
        })).await
    }
    pub async fn revoke_approval_delegation_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        reason: &str,
    ) -> Result<()> {
        let engine = self.clone();
        let scope = scope.clone();
        let reason = reason.trim().to_owned();
        tx.coordinate(move |tx|Box::pin(async move {
            engine.writer(tx.context(),&scope,id)?;let scope=engine.live(tx.sql(),&scope).await?;engine.approval_identities(tx.sql(),&scope).await?;
            if scope.impersonator().is_some() {return Err(Error::Forbidden);}
            let row=tx.sql().query_opt("SELECT case_key,company_id,grantor FROM base_workflow_approval_delegations WHERE tenant_id=$1 AND id=$2",&[&scope.tenant(),&id]).await?.ok_or(Error::NotFound)?;
            let case:String=row.get(0);let company:i64=row.get(1);if row.get::<_,i64>(2)!=scope.user() {return Err(Error::Forbidden);}
            let declaration=engine.approval_case(&case)?;
            bilibi_authz::authorize_key(tx.sql(),&scope,declaration.delegation_capability).await?;
            check_reason(&declaration,&reason,true)?;
            engine.adapter(&case)?.authorize_company(tx.sql(),&scope,company,ApprovalAccess::Delegate).await?;
            Self::policy_lock(tx.sql(),&scope,company,&case,true).await?;
            tx.mutate(move |sql|Box::pin(async move {
                if sql.execute("UPDATE base_workflow_approval_delegations SET revoked_at=now(),version=version+1 WHERE tenant_id=$1 AND id=$2 AND version=$3 AND revoked_at IS NULL",&[&scope.tenant(),&id,&version]).await?!=1 {return Err(Error::Conflict);}
                let event:i64=sql.query_one("INSERT INTO base_workflow_approval_delegation_events(tenant_id,delegation_id,event,actor,detail) VALUES($1,$2,'revoked',$3,$4) RETURNING id",&[&scope.tenant(),&id,&scope.user(),&json!({"reason":reason})]).await?.get(0);
                Ok(((),vec![updated("workflow.approval_delegation",id,json!({"revoked":false,"version":version}),json!({"revoked":true,"version":version+1,"reason":reason})),change("workflow.approval_delegation_event",event,json!({"delegation":id,"event":"revoked"}))]))
            })).await
        })).await
    }
}

// Never infer the initiator's original person from today's account links.
// An impersonator may also have been captured as a participant, so only
// accept an unambiguous person recorded at submission.
pub(super) async fn recall_actor(
    sql: &Transaction<'_>,
    scope: &Scope,
    saved: &ApprovalRequest,
    adapter: &dyn ApprovalAdapter,
) -> Result<bool> {
    if saved.initiator == scope.user() {
        return Ok(true);
    }
    if !adapter.recall_by_person(&saved.case) || scope.impersonator().is_some() {
        return Ok(false);
    }
    let Some(person) = scope.actor().person() else {
        return Ok(false);
    };
    let rows = sql
        .query(
            "SELECT kind, identity_id FROM base_workflow_approval_participants
         WHERE tenant_id=$1 AND request_id=$2 AND role='initiator'",
            &[&scope.tenant(), &saved.id],
        )
        .await?;
    Ok(rows.len() == 2
        && rows.iter().all(|r| {
            let id = r.get::<_, i64>(1);
            match r.get::<_, &str>(0) {
                "person" => id == person.get(),
                "account" => id == saved.initiator,
                _ => false,
            }
        }))
}

impl Engine {
    pub async fn approval_delegations(
        &self,
        db: &mut Db,
        scope: &Scope,
        case: &str,
        company: i64,
        after: i64,
        limit: i64,
    ) -> Result<Vec<Value>> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let value = self
            .approval_delegations_on(&sql, scope, case, company, after, limit)
            .await?;
        sql.commit().await?;
        Ok(value)
    }
    /// [`Self::approval_delegations`] in the caller's transaction (ADR 38).
    pub(crate) async fn approval_delegations_on(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        case: &str,
        company: i64,
        after: i64,
        limit: i64,
    ) -> Result<Vec<Value>> {
        if !(1..=100).contains(&limit) || after < 0 {
            return Err(Error::Invalid);
        }
        let scope = self.live(sql, scope).await?;
        self.approval_identities(sql, &scope).await?;
        let declaration = self.approval_case(case)?;
        bilibi_authz::authorize_key(sql, &scope, declaration.delegation_capability).await?;
        self.adapter(case)?
            .authorize_company(sql, &scope, company, ApprovalAccess::Delegate)
            .await?;
        let rows=sql.query("SELECT id,version,delegate,to_char(starts_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),to_char(ends_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"'),revoked_at IS NOT NULL FROM base_workflow_approval_delegations WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 AND grantor=$4 AND id>$5 ORDER BY id LIMIT $6",&[&scope.tenant(),&company,&case,&scope.user(),&after,&limit]).await?;
        let values=rows.iter().map(|r|json!({"id":r.get::<_,i64>(0),"version":r.get::<_,i64>(1),"delegate":r.get::<_,i64>(2),"starts":r.get::<_,String>(3),"ends":r.get::<_,String>(4),"revoked":r.get::<_,bool>(5)})).collect();
        Ok(values)
    }
}
