//! Control exceptions: recording, listing and review.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlException {
    pub case: String,
    pub subject_id: i64,
    pub revision: String,
    pub kind: String,
    pub control_reference: String,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalException {
    pub id: i64,
    pub company: i64,
    pub case: String,
    pub subject_id: i64,
    pub revision: String,
    pub request: Option<i64>,
    pub kind: String,
    pub reason: String,
    pub control_reference: String,
    pub reviewed: bool,
    pub reviewable: bool,
    pub label: String,
    pub owner_url: String,
    pub actor: i64,
    pub impersonator: Option<i64>,
    pub agent_connection: Option<i64>,
    pub trace_id: Option<String>,
    pub created_at: String,
    pub reviewer: Option<i64>,
    pub review_note: Option<String>,
    pub reviewed_at: Option<String>,
}
impl Engine {
    /// Evidence of an already-authorized owner override. This does not grant
    /// permission or manufacture a second person's prior approval.
    pub async fn record_control_exception_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: ControlException,
    ) -> Result<i64> {
        let engine = self.clone();
        let scope = scope.clone();
        tx.coordinate(move |tx|Box::pin(async move {
            engine.writer(tx.context(),&scope,input.subject_id)?;let scope=engine.live(tx.sql(),&scope).await?;
            let ids=engine.approval_identities(tx.sql(),&scope).await?;let case=engine.approval_case(&input.case)?;
            check_reason(&case,&input.reason,true)?;
            if !crate::approval_policy::label(&input.kind) || !crate::approval_policy::label(&input.control_reference) {return Err(Error::Invalid);}
            let subject=engine.load(tx.sql(),&scope,engine.registry.owned_subject(case.subject)?,input.subject_id,Load::Lock,Operation::ExecuteAction).await?;
            let adapter=engine.adapter(case.key)?;
            adapter.authorize_control(tx.sql(),&scope,&subject,&input.kind,&input.control_reference).await?;
            let mut facts=adapter.inspect(tx.sql(),&scope,&subject,ApprovalAccess::Read).await?;
            engine.prove_subject_identities(tx.sql(),&scope,&mut facts).await?;
            adapter.authorize_company(tx.sql(),&scope,facts.company,ApprovalAccess::Read).await?;
            check_facts(&case,&facts)?;if facts.revision!=input.revision {return Err(Error::Conflict);}
            let mut participants=facts.preparers;participants.extend(&facts.beneficiaries);participants.extend(&ids);
            let trace=tx.context().trace_id.clone();
            tx.mutate(move |sql|Box::pin(async move {
                let id:i64=sql.query_one("INSERT INTO base_workflow_control_exceptions(tenant_id,company_id,case_key,subject_type,subject_id,revision,kind,control_reference,reason,participants,actor,impersonator,agent_connection,trace_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) RETURNING id",&[&scope.tenant(),&facts.company,&case.key,&case.subject,&input.subject_id,&input.revision,&input.kind,&input.control_reference,&input.reason.trim(),&json!(participants),&scope.user(),&scope.impersonator().map(|p|p.user()),&scope.agent().map(|a|a.connection()),&trace]).await?.get(0);
                Ok((id,vec![change("workflow.control_exception",id,json!({"case":case.key,"subject_id":input.subject_id,"kind":input.kind,"reason":input.reason,"participants":participants}))]))
            })).await
        })).await
    }
    pub async fn approval_exceptions(
        &self,
        db: &mut Db,
        scope: &Scope,
        after: i64,
        limit: i64,
        company: Option<i64>,
        case_filter: Option<&str>,
        unreviewed: bool,
    ) -> Result<(Vec<ApprovalException>, Option<i64>)> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let value = self
            .approval_exceptions_on(&sql, scope, after, limit, company, case_filter, unreviewed)
            .await?;
        sql.commit().await?;
        Ok(value)
    }
    /// [`Self::approval_exceptions`] in the caller's transaction (ADR 38).
    pub(crate) async fn approval_exceptions_on(
        &self,
        sql: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        after: i64,
        limit: i64,
        company: Option<i64>,
        case_filter: Option<&str>,
        unreviewed: bool,
    ) -> Result<(Vec<ApprovalException>, Option<i64>)> {
        if !(1..=100).contains(&limit) || after < 0 {
            return Err(Error::Invalid);
        }
        let scope = self.live(sql, scope).await?;
        let reader_ids = self.approval_identities(sql, &scope).await?;
        let mut cursor = after;
        let mut entries = Vec::new();
        let mut more = false;
        for _ in 0..5 {
            let rows=sql.query("SELECT e.*,r.id IS NOT NULL AS reviewed,r.reviewer,r.note AS review_note,to_char(r.created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS reviewed_at,to_char(e.created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS created FROM base_workflow_control_exceptions e LEFT JOIN base_workflow_control_reviews r ON r.tenant_id=e.tenant_id AND r.exception_id=e.id WHERE e.tenant_id=$1 AND e.id>$2 AND ($3::bigint IS NULL OR e.company_id=$3) AND ($4::text IS NULL OR e.case_key=$4) AND (NOT $5 OR r.id IS NULL) ORDER BY e.id LIMIT 100",&[&scope.tenant(),&cursor,&company,&case_filter,&unreviewed]).await?;
            more = rows.len() == 100;
            // Fetch the page's evidence once. Decode it only after the owner
            // admits the exception, in the same order as the cursor.
            let ids: Vec<i64> = rows.iter().filter_map(|r| r.get("request_id")).collect();
            let mut requests = BTreeMap::new();
            if !ids.is_empty() {
                for saved in sql.query(
                    "SELECT a.*,
                        ARRAY(SELECT p.identity_id FROM base_workflow_approval_participants p
                              WHERE p.tenant_id=a.tenant_id AND p.request_id=a.id AND p.kind='account') AS accounts,
                        ARRAY(SELECT p.identity_id FROM base_workflow_approval_participants p
                              WHERE p.tenant_id=a.tenant_id AND p.request_id=a.id AND p.kind='person') AS people,
                        COALESCE((SELECT jsonb_agg(d.identities) FROM base_workflow_approval_decisions d
                                  WHERE d.tenant_id=a.tenant_id AND d.request_id=a.id), '[]') AS voters
                 FROM base_workflow_approval_requests a WHERE a.tenant_id=$1 AND a.id=ANY($2)",
                    &[&scope.tenant(), &ids],
                ).await? {
                    requests.insert(saved.get::<_, i64>("id"), saved);
                }
            }
            for row in rows {
                cursor = row.get("id");
                let key: String = row.get("case_key");
                let case = match self.approval_case(&key) {
                    Ok(c) => c,
                    Err(Error::NotFound) => continue,
                    Err(e) => return Err(e),
                };
                let subject = match self
                    .load(
                        sql,
                        &scope,
                        self.registry.owned_subject(case.subject)?,
                        row.get("subject_id"),
                        Load::Read,
                        Operation::Read,
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(Error::Forbidden | Error::NotFound | Error::Unauthorized) => continue,
                    Err(e) => return Err(e),
                };
                let adapter = self.adapter(case.key)?;
                let mut facts = match adapter
                    .inspect(sql, &scope, &subject, ApprovalAccess::Read)
                    .await
                {
                    Ok(facts) => facts,
                    Err(Error::Forbidden | Error::NotFound | Error::Unauthorized) => continue,
                    Err(e) => return Err(e),
                };
                match adapter
                    .authorize_company(sql, &scope, row.get("company_id"), ApprovalAccess::Read)
                    .await
                {
                    Ok(()) => {}
                    Err(Error::Forbidden | Error::NotFound | Error::Unauthorized) => continue,
                    Err(e) => return Err(e),
                }
                match check_facts(&case, &facts) {
                    Ok(()) => {}
                    Err(Error::Invalid) => continue,
                    Err(e) => return Err(e),
                }
                if facts.company != row.get::<_, i64>("company_id") {
                    continue;
                }
                match self.prove_subject_identities(sql, &scope, &mut facts).await {
                    Ok(()) => {}
                    Err(Error::Forbidden | Error::NotFound | Error::Unauthorized) => continue,
                    Err(e) => return Err(e),
                }
                let mut participants: ApprovalIdentities =
                    serde_json::from_value(row.get("participants")).map_err(|_| Error::Invalid)?;
                participants.extend(&facts.preparers);
                participants.extend(&facts.beneficiaries);
                let mut terminal = true;
                if let Some(request_id) = row.get::<_, Option<i64>>("request_id") {
                    let saved = requests.get(&request_id).ok_or(Error::Internal)?;
                    terminal = request(saved)?.state != "awaiting";
                    participants
                        .accounts
                        .extend(saved.get::<_, Vec<i64>>("accounts"));
                    participants
                        .people
                        .extend(saved.get::<_, Vec<i64>>("people"));
                    let Json(voters): Json<Vec<ApprovalIdentities>> =
                        saved.try_get("voters").map_err(|_| Error::Invalid)?;
                    for voter in voters {
                        participants.extend(&voter);
                    }
                }
                entries.push(ApprovalException {
                    reviewable: terminal
                        && !row.get::<_, bool>("reviewed")
                        && !reader_ids.overlaps(&participants)
                        && bilibi_authz::decide(sql, &scope, case.review_capability)
                            .await?
                            .allowed,
                    label: facts.label,
                    owner_url: facts.url,
                    actor: row.get("actor"),
                    impersonator: row.get("impersonator"),
                    agent_connection: row.get("agent_connection"),
                    trace_id: row.get("trace_id"),
                    created_at: row.get("created"),
                    reviewer: row.get("reviewer"),
                    review_note: row.get("review_note"),
                    reviewed_at: row.get("reviewed_at"),
                    id: cursor,
                    company: row.get("company_id"),
                    case: key,
                    subject_id: row.get("subject_id"),
                    revision: row.get("revision"),
                    request: row.get("request_id"),
                    kind: row.get("kind"),
                    reason: row.get("reason"),
                    control_reference: row.get("control_reference"),
                    reviewed: row.get("reviewed"),
                });
                if entries.len() == limit as usize {
                    return Ok((entries, Some(cursor)));
                }
            }
            if !more {
                break;
            }
        }
        Ok((entries, more.then_some(cursor)))
    }
    pub async fn review_approval_exception_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        note: &str,
    ) -> Result<()> {
        let engine = self.clone();
        let scope = scope.clone();
        let note = note.trim().to_owned();
        tx.coordinate(move |tx|Box::pin(async move {
            engine.writer(tx.context(),&scope,id)?;let scope=engine.live(tx.sql(),&scope).await?;
            let ids=engine.approval_identities(tx.sql(),&scope).await?;
            let row=tx.sql().query_opt("SELECT * FROM base_workflow_control_exceptions WHERE tenant_id=$1 AND id=$2",&[&scope.tenant(),&id]).await?.ok_or(Error::NotFound)?;
            let key:String=row.get("case_key");let case=engine.approval_case(&key)?;check_reason(&case,&note,false)?;
            bilibi_authz::authorize_key(tx.sql(),&scope,case.review_capability).await?;
            let subject=engine.load(tx.sql(),&scope,engine.registry.owned_subject(case.subject)?,row.get("subject_id"),Load::Lock,Operation::ExecuteAction).await?;
            let adapter=engine.adapter(case.key)?;let mut facts=adapter.inspect(tx.sql(),&scope,&subject,ApprovalAccess::Review).await?;
            engine.prove_subject_identities(tx.sql(),&scope,&mut facts).await?;
            adapter.authorize_company(tx.sql(),&scope,row.get("company_id"),ApprovalAccess::Review).await?;
            let mut participants:ApprovalIdentities=serde_json::from_value(row.get("participants")).map_err(|_|Error::Invalid)?;
            participants.extend(&facts.preparers);participants.extend(&facts.beneficiaries);
            if let Some(request_id)=row.get::<_,Option<i64>>("request_id") {
                let row=tx.sql().query_one("SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 FOR UPDATE",&[&scope.tenant(),&request_id]).await?;
                let saved=request(&row)?;if saved.state=="awaiting" {return Err(Error::Conflict);}
                participants.extend(&engine.excluded(tx.sql(),&scope,&saved).await?);
                for row in tx.sql().query("SELECT identities FROM base_workflow_approval_decisions WHERE tenant_id=$1 AND request_id=$2",&[&scope.tenant(),&request_id]).await? {
                    participants.extend(&serde_json::from_value(row.get(0)).map_err(|_|Error::Invalid)?);
                }
            }
            if ids.overlaps(&participants) {return Err(Error::Forbidden);}
            let request_id:Option<i64>=row.get("request_id");let trace=tx.context().trace_id.clone();
            tx.mutate(move |sql|Box::pin(async move {
                let review:i64=sql.query_opt("INSERT INTO base_workflow_control_reviews(tenant_id,exception_id,reviewer,impersonator,identities,note,agent_connection,trace_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(tenant_id,exception_id) DO NOTHING RETURNING id",&[&scope.tenant(),&id,&scope.user(),&scope.impersonator().map(|i|i.user()),&json!(ids),&note,&scope.agent().map(|a|a.connection()),&trace]).await?.ok_or(Error::Conflict)?.get(0);
                let mut changes=vec![change("workflow.control_review",review,json!({"exception":id,"reviewer":scope.user(),"identities":ids,"note":note}))];
                if let Some(request_id)=request_id {event(sql,&scope,request_id,"exception_reviewed",json!({"exception":id,"review":review,"reason":note,"agent_connection":scope.agent().map(|a|a.connection())}),&mut changes).await?;}
                Ok(((),changes))
            })).await
        })).await
    }
}
