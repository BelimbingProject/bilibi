//! One approval item, its detail and its history.
use super::*;

impl Engine {
    // Only an eligible badge entry returns Ok(None). Hidden requests still
    // return the same refusals as they do for the list and detail page.
    pub(crate) async fn approval_item(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        saved: ApprovalRequest,
        row: &Row,
        ids: &ApprovalIdentities,
        waiting: Option<WaitingSubject<'_>>,
    ) -> Result<Option<ApprovalItem>> {
        if saved.state != "awaiting" {
            return Err(Error::Conflict);
        }
        let case = saved.enforce(self.approval_case(&saved.case)?)?;
        if case.forbid_impersonation && scope.impersonator().is_some() {
            return Err(Error::Forbidden);
        }
        let owner = self.registry.owned_subject(case.subject)?;
        let loaded;
        let subject = if let Some(work) = &waiting {
            // ReadRun alone never grants Read. Match the proven run to the
            // request before passing its facts to the case owner.
            if self.registry.owned_subject(work.kind)?.key != owner.key
                || self.registry.owned_subject(&saved.subject_type)?.key != owner.key
                || work.subject.id != saved.subject_id
                || work.subject.tenant != scope.tenant()
            {
                return Err(Error::Conflict);
            }
            owner
                .adapter
                .authorize(sql, scope, work.subject, Operation::Read)
                .await?;
            work.subject
        } else {
            loaded = self
                .load(
                    sql,
                    scope,
                    owner,
                    saved.subject_id,
                    Load::Read,
                    Operation::Read,
                )
                .await?;
            &loaded
        };
        let adapter = self.adapter(case.key)?;
        let mut facts = adapter
            .inspect(sql, scope, subject, ApprovalAccess::Read)
            .await?;
        self.prove_subject_identities(sql, scope, &mut facts)
            .await?;
        check_facts(&case, &facts)?;
        adapter
            .authorize_company(sql, scope, facts.company, ApprovalAccess::Read)
            .await?;
        if facts.company != saved.company || facts.revision != saved.revision {
            return Err(Error::Conflict);
        }
        let (_, policy) = self.request_policy(sql, scope, &saved, &case).await?;
        let stage = saved.stages.get(saved.stage_index).ok_or(Error::Invalid)?;
        let Json(prior): Json<Vec<PriorDecision>> =
            row.try_get("prior_decisions").map_err(|_| Error::Invalid)?;
        let Json(mut excluded): Json<ApprovalIdentities> =
            row.try_get("excluded").map_err(|_| Error::Invalid)?;
        excluded.extend(&facts.beneficiaries);
        let escalated: Vec<String> = row.get("escalated");
        let mut seats = Vec::new();
        let mut covering_for = None;
        for seat in &stage.seats {
            if prior
                .iter()
                .any(|vote| vote.seat_key == seat.key && vote.stage_key == stage.key)
            {
                continue;
            }
            if let Some(delegation) = self
                .eligible(
                    sql,
                    scope,
                    Eligibility {
                        case: &case,
                        subject,
                        facts: &facts,
                        excluded: &excluded,
                        escalated: escalated.contains(&seat.key),
                        allow_preparer: policy.allow_preparer && case.allow_preparer,
                    },
                    seat,
                    ids,
                )
                .await?
            {
                let mut accountable = ids.clone();
                if let Some((_, _, grantor)) = delegation {
                    accountable.extend(&self.account_ids(sql, scope, grantor).await?);
                }
                let overlap = prior.iter().any(|vote| {
                    (vote.stage_key == stage.key || policy.distinct_stages || case.distinct_stages)
                        && vote.identities.overlaps(&accountable)
                });
                if !overlap {
                    seats.push(seat.key.clone());
                    covering_for = delegation.map(|(_, _, g)| g);
                }
            }
        }
        if seats.is_empty() {
            return Err(Error::Forbidden);
        }
        let hours = stage
            .seats
            .iter()
            .filter_map(|s| s.reminder_hours.or(s.escalation_hours))
            .min()
            .map(i64::from);
        let due_at = if let Some(hours) = hours {
            let activated = row.get::<_, std::time::SystemTime>("activated_at");
            let due = jiff::Timestamp::try_from(activated)
                .and_then(|at| at.checked_add(jiff::SignedDuration::from_hours(hours)))
                .map_err(|_| Error::Invalid)?;
            Some(format!("{due:.6}"))
        } else {
            None
        };
        if waiting.is_some_and(|work| work.counts_only) {
            return Ok(None);
        }
        let completed = prior
            .iter()
            .filter(|vote| vote.stage_key == stage.key)
            .count();
        let blocked = if saved.final_approval(completed) {
            adapter.approval_blocked(sql, scope, &facts).await?
        } else {
            None
        };
        Ok(Some(ApprovalItem {
            amount: adapter.todo_amount(&facts),
            waiting_label: adapter
                .waiting_label(&facts)
                .filter(|label| !label.trim().is_empty()),
            warning: adapter.approval_warning(&facts),
            deletes: adapter
                .permanent_deletion(case.key)
                .map(|name| name(&facts)),
            blocked,
            request: saved,
            label: facts.label,
            summary: facts.summary,
            approval_reason_required: case.approval_reason || policy.approval_reason,
            owner_url: facts.url,
            subject_version: subject.version,
            submitted_at: String::new(),
            stage_started_at: String::new(),
            due_at,
            seats,
            covering_for,
        }))
    }
    pub async fn approval_detail(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
    ) -> Result<ApprovalItem> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let item = self.approval_detail_on(&sql, scope, id).await?;
        sql.commit().await?;
        Ok(item)
    }
    /// The same live eligibility and version read on an owner's current
    /// transaction. Use this when previewing an owner contract so its company
    /// lock and uncommitted changes share the decision's connection.
    pub async fn approval_detail_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
    ) -> Result<ApprovalItem> {
        let scope = self.live(sql, scope).await?;
        let ids = self.approval_identities(sql, &scope).await?;
        let row = sql
            .query_opt(
                &format!("{ITEM_SELECT} AND r.id=$2"),
                &[&scope.tenant(), &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        self.approval_item(sql, &scope, request(&row)?, &row, &ids, None)
            .await?
            .ok_or(Error::Internal)
    }
    pub async fn approval_history(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        after: i64,
        limit: i64,
    ) -> Result<ApprovalHistory> {
        self.read_approval_history(db, scope, id, after, limit, false)
            .await
    }

    /// The decision page labels the current record separately from the votes.
    pub(crate) async fn approval_page_history(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        after: i64,
        limit: i64,
    ) -> Result<ApprovalHistory> {
        self.read_approval_history(db, scope, id, after, limit, true)
            .await
    }

    async fn read_approval_history(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        after: i64,
        limit: i64,
        show_current: bool,
    ) -> Result<ApprovalHistory> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let history = self
            .read_approval_history_on(&sql, scope, id, after, limit, show_current)
            .await?;
        sql.commit().await?;
        Ok(history)
    }
    /// The same authorized history read on an owner's current transaction.
    /// A submitter recalling a request need not be an eligible approver.
    pub async fn approval_history_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
        after: i64,
        limit: i64,
    ) -> Result<ApprovalHistory> {
        self.read_approval_history_on(sql, scope, id, after, limit, false)
            .await
    }

    async fn read_approval_history_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        id: i64,
        after: i64,
        limit: i64,
        show_current: bool,
    ) -> Result<ApprovalHistory> {
        if !(1..=100).contains(&limit) || after < 0 {
            return Err(Error::Invalid);
        }
        let scope = self.live(sql, scope).await?;
        let row = sql
            .query_opt(
                "SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let saved = request(&row)?;
        let case = self.approval_case(&saved.case)?;
        let subject = self
            .load(
                sql,
                &scope,
                self.registry.owned_subject(case.subject)?,
                saved.subject_id,
                Load::Read,
                Operation::Read,
            )
            .await?;
        let adapter = self.adapter(case.key)?;
        let facts = adapter
            .inspect(sql, &scope, &subject, ApprovalAccess::Read)
            .await?;
        adapter
            .authorize_company(sql, &scope, saved.company, ApprovalAccess::Read)
            .await?;
        check_facts(&case, &facts)?;
        if facts.company != saved.company {
            return Err(Error::Forbidden);
        }
        let (rejection, replaced_by) = if show_current {
            let rejection = if saved.state == "rejected" {
                sql.query_opt(
                    "SELECT actor, COALESCE(detail->>'reason','') FROM base_workflow_approval_events WHERE tenant_id=$1 AND request_id=$2 AND event='decision' AND detail->>'state'='rejected' ORDER BY id DESC LIMIT 1",
                    &[&scope.tenant(), &saved.id],
                )
                .await?
                .map(|row| ApprovalRejection {
                    actor: row.get(0),
                    reason: row.get(1),
                })
            } else {
                None
            };
            // A later request for another revision of the same subject replaced
            // this one. It shares this request's company and subject, which the
            // read above authorized, so a reader of this page may open it too.
            let replaced_by = if facts.revision != saved.revision {
                sql.query_opt(
                    "SELECT id FROM base_workflow_approval_requests WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 AND subject_type=$4 AND subject_id=$5 AND revision<>$6 AND id>$7 ORDER BY id DESC LIMIT 1",
                    &[
                        &scope.tenant(),
                        &saved.company,
                        &saved.case,
                        &saved.subject_type,
                        &saved.subject_id,
                        &saved.revision,
                        &saved.id,
                    ],
                )
                .await?
                .map(|row| row.get::<_, i64>(0))
            } else {
                None
            };
            (rejection, replaced_by)
        } else {
            (None, None)
        };
        let replaced = replaced_by.is_some();
        let current =
            !replaced && (facts.revision == saved.revision || (show_current && saved.decided()));
        let page_facts = if show_current && current {
            adapter.approval_page_facts(sql, &scope, &subject).await?
        } else {
            Vec::new()
        };
        let page_sections = if show_current && current {
            let sections = adapter
                .approval_page_sections(sql, &scope, &subject)
                .await?;
            for section in &sections {
                if let ApprovalPageSection::Table(table) = section {
                    table.validate()?;
                }
            }
            sections
        } else {
            Vec::new()
        };
        let deletion = if show_current
            && saved.state == "approved"
            && adapter.permanent_deletion(case.key).is_some()
        {
            adapter.deletion_progress(sql, &scope, &subject).await?
        } else {
            None
        };
        let summary = if current { facts.summary } else { Vec::new() };
        let rows=sql.query("SELECT id,event,actor,impersonator,detail,to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') FROM base_workflow_approval_events WHERE tenant_id=$1 AND request_id=$2 AND id>$3 ORDER BY id LIMIT $4",&[&scope.tenant(),&id,&after,&(limit+1)]).await?;
        let events=rows.iter().take(limit as usize).map(|r|json!({"id":r.get::<_,i64>(0),"event":r.get::<_,String>(1),"actor":r.get::<_,i64>(2),"impersonator":r.get::<_,Option<i64>>(3),"detail":r.get::<_,Value>(4),"at":r.get::<_,String>(5)})).collect::<Vec<_>>();
        let next_cursor = if rows.len() > limit as usize {
            events.last().and_then(|e| e["id"].as_i64())
        } else {
            None
        };
        let policy=sql.query_one("SELECT policy,version,digest,reason FROM base_workflow_approval_policies WHERE tenant_id=$1 AND id=$2",&[&scope.tenant(),&saved.policy_id]).await?;
        let can_recall = saved.state == "awaiting"
            && recall_actor(sql, &scope, &saved, adapter.as_ref()).await?
            && (!adapter.recall_by_person(&saved.case)
                || match adapter
                    .inspect(sql, &scope, &subject, ApprovalAccess::Recall)
                    .await
                {
                    Ok(_) => true,
                    Err(
                        Error::Forbidden
                        | Error::NotFound
                        | Error::Unauthorized
                        | Error::Refused(_),
                    ) => false,
                    Err(e) if e.is_conflict() => false,
                    Err(e) => return Err(e),
                });
        Ok(ApprovalHistory {
            can_recall,
            policy: serde_json::from_value(policy.get(0)).map_err(|_| Error::Invalid)?,
            policy_version: policy.get(1),
            policy_digest: policy.get(2),
            policy_reason: policy.get(3),
            owner_url: facts.url,
            label: facts.label,
            summary,
            page_facts,
            page_sections,
            rejection,
            replaced_by,
            deletion,
            request: saved,
            events,
            next_cursor,
        })
    }
}
