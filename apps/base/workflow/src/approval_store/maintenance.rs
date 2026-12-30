//! The sweep that keeps waiting approvals moving.
use super::*;

const MAINTAIN: &str = "workflow.approvals.maintain";
const PRINCIPAL: &str = "workflow-approval-maintenance";
impl Engine {
    /// Existing scheduled Workflow maintenance invokes this sweep. It uses a
    /// named, explicitly granted principal, and can only remind or reassign.
    pub(crate) async fn sweep_approvals(&self, db: &mut Db, limit: i64) -> Result<()> {
        // The reviewed Queue job owns the durable execution lease. A saved
        // per-tenant keyset cursor bounds each pass and advances past missing
        // owners. A crash resumes later rows; wrapping retries earlier work.
        let client = db.get().await?;
        let tenants=client.query("SELECT DISTINCT tenant_id FROM base_workflow_approval_requests WHERE state='awaiting' ORDER BY tenant_id",&[]).await?;
        db.release();
        for tenant in tenants {
            let tenant: i64 = tenant.get(0);
            let candidates = match self.approval_maintenance_page(db, tenant, limit).await {
                Ok(ids) => ids,
                Err(Error::Forbidden | Error::Unauthorized | Error::NotFound) => {
                    bilibi_module_registry::server_log!(Warning,
                        "workflow approval maintenance unavailable in tenant {tenant}: grant or tenant unavailable"
                    );
                    continue;
                }
                Err(e) => return Err(e),
            };
            for id in candidates {
                match self.maintain_approval(db, tenant, id).await {
                    Ok(()) => {}
                    Err(
                        Error::Forbidden
                        | Error::NotFound
                        | Error::Invalid
                        | Error::Unauthorized
                        | Error::Conflict
                        | Error::Stale { .. },
                    ) => bilibi_module_registry::server_log!(Warning,
                        "workflow approval maintenance deferred request {id}: permission, owner or routing unavailable"
                    ),
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }
    async fn approval_maintenance_page(
        &self,
        db: &mut Db,
        tenant: i64,
        limit: i64,
    ) -> Result<Vec<i64>> {
        use bilibi_authz::SystemAuthentication;
        let client = db.get_mut().await?;
        let system =
            bilibi_authz::SystemScope::rehydrate(&**client, tenant, Some(PRINCIPAL)).await?;
        let scope = self.authentication.for_system(&**client, &system).await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                scope.mutation_context("workflow.approval.scan"),
            )
            .await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, MAINTAIN).await?;
        let inserted=tx.sql().execute("INSERT INTO base_workflow_approval_maintenance(tenant_id) VALUES($1) ON CONFLICT DO NOTHING",&[&tenant]).await? != 0;
        if inserted {
            tx.record(Change {
                kind: "workflow.approval_maintenance_cursor".into(),
                id: tenant,
                old: Value::Null,
                new: json!({"last_request":0}),
            })
            .await?;
        }
        let Some(row)=tx.sql().query_opt("SELECT last_request FROM base_workflow_approval_maintenance WHERE tenant_id=$1 FOR UPDATE SKIP LOCKED",&[&tenant]).await? else {return Ok(Vec::new());};
        let previous: i64 = row.get(0);
        let mut rows=tx.sql().query("SELECT id FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id>$2 AND state='awaiting' ORDER BY id LIMIT $3",&[&tenant,&previous,&limit]).await?;
        if rows.is_empty() && previous > 0 {
            rows=tx.sql().query("SELECT id FROM base_workflow_approval_requests WHERE tenant_id=$1 AND state='awaiting' ORDER BY id LIMIT $2",&[&tenant,&limit]).await?;
        }
        let ids = rows.iter().map(|r| r.get::<_, i64>(0)).collect::<Vec<_>>();
        let next = ids.last().copied().unwrap_or(0);
        if next == previous && !inserted {
            return Ok(ids);
        }
        if next != previous {
            tx.mutate(move |sql|Box::pin(async move {
                sql.execute("UPDATE base_workflow_approval_maintenance SET last_request=$2 WHERE tenant_id=$1",&[&tenant,&next]).await?;
                Ok(((),vec![Change{kind:"workflow.approval_maintenance_cursor".into(),id:tenant,old:json!({"last_request":previous}),new:json!({"last_request":next})}]))
            })).await?;
        }
        tx.commit().await?;
        Ok(ids)
    }
    async fn maintain_approval(&self, db: &mut Db, tenant: i64, id: i64) -> Result<()> {
        use bilibi_authz::SystemAuthentication;
        let client = db.get_mut().await?;
        let system =
            bilibi_authz::SystemScope::rehydrate(&**client, tenant, Some(PRINCIPAL)).await?;
        let scope = self.authentication.for_system(&**client, &system).await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                scope.mutation_context("workflow.approval.maintained"),
            )
            .await?;
        bilibi_authz::authorize_key(tx.sql(), &scope, MAINTAIN).await?;
        let row = tx
            .sql()
            .query_opt(
                "SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let candidate = request(&row)?;
        let case = candidate.enforce(self.approval_case(&candidate.case)?)?;
        let owner = self.registry.owned_subject(case.subject)?;
        let subject = owner
            .adapter
            .maintenance_load(tx.sql(), &system, candidate.subject_id)
            .await?;
        if subject.tenant != tenant || subject.id != candidate.subject_id {
            return Err(Error::Invalid);
        }
        let adapter = self.adapter(case.key)?;
        let mut facts = adapter.maintenance(tx.sql(), &system, &subject).await?;
        self.prove_subject_identities(tx.sql(), &scope, &mut facts)
            .await?;
        check_facts(&case, &facts)?;
        Self::policy_lock(tx.sql(), &scope, facts.company, case.key, false).await?;
        let row=tx.sql().query_one("SELECT *,floor(extract(epoch FROM (now()-activated_at))/3600)::bigint AS elapsed FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2 FOR UPDATE",&[&tenant,&id]).await?;
        let saved = request(&row)?;
        if saved.state != "awaiting"
            || saved.revision != facts.revision
            || saved.company != facts.company
        {
            return Ok(());
        }
        let elapsed: i64 = row.get("elapsed");
        let stage = saved.stages.get(saved.stage_index).ok_or(Error::Invalid)?;
        // Match the owner -> policy -> request -> run/work lock order used by
        // votes. Maintenance holds no approval authority and invokes no effect.
        tx.sql()
            .query_one(
                "SELECT id FROM base_workflow_process_runs WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                &[&tenant, &saved.run_id.ok_or(Error::Invalid)?],
            )
            .await?;
        tx.sql().query("SELECT id FROM base_workflow_process_work_items WHERE tenant_id=$1 AND run_id=$2 ORDER BY id FOR UPDATE",&[&tenant,&saved.run_id]).await?;
        let (_, policy) = self.request_policy(tx.sql(), &scope, &saved, &case).await?;
        let mut due = Vec::new();
        for seat in &stage.seats {
            if tx.sql().query_one("SELECT EXISTS(SELECT 1 FROM base_workflow_approval_decisions WHERE tenant_id=$1 AND request_id=$2 AND stage_key=$3 AND seat_key=$4)",&[&tenant,&id,&stage.key,&seat.key]).await?.get::<_,bool>(0){continue;}
            let escalated:bool=tx.sql().query_one("SELECT EXISTS(SELECT 1 FROM base_workflow_approval_notices WHERE tenant_id=$1 AND request_id=$2 AND stage_key=$3 AND seat_key=$4 AND notice_key='escalated')",&[&tenant,&id,&stage.key,&seat.key]).await?.get(0);
            let escalate = !escalated
                && seat
                    .escalation_hours
                    .is_some_and(|hours| elapsed >= i64::from(hours));
            let reminder = seat
                .reminder_hours
                .filter(|hours| elapsed >= i64::from(*hours))
                .map(|hours| elapsed / i64::from(hours));
            if !escalate && reminder.is_none() {
                continue;
            }
            let notice_key = if escalate {
                "escalated".into()
            } else {
                format!("reminder:{}", reminder.unwrap_or(0))
            };
            if !escalate && tx.sql().query_one("SELECT EXISTS(SELECT 1 FROM base_workflow_approval_notices WHERE tenant_id=$1 AND request_id=$2 AND stage_key=$3 AND seat_key=$4 AND routing_version=$5 AND notice_key=$6)",&[&tenant,&id,&stage.key,&seat.key,&saved.routing_version,&notice_key]).await?.get::<_,bool>(0) {
                continue;
            }
            due.push((seat, escalated, escalate, notice_key));
        }
        if due.is_empty() {
            return Ok(());
        }
        let mut routed = Vec::new();
        let mut seat_routes = serde_json::Map::new();
        for (seat, escalated, _, _) in &due {
            let selector = if *escalated {
                seat.escalation.as_ref().ok_or(Error::Invalid)?
            } else {
                &seat.selector
            };
            let mut holders = self
                .approval_recipients(
                    tx.sql(),
                    &scope,
                    RecipientContext {
                        case: &case,
                        subject: &subject,
                        facts: &facts,
                        saved: &saved,
                        seat,
                        selector,
                        allow_preparer: policy.allow_preparer && case.allow_preparer,
                        distinct_stages: policy.distinct_stages || case.distinct_stages,
                    },
                )
                .await?;
            holders.sort();
            holders.dedup();
            routed.extend(&holders);
            seat_routes.insert(seat.key.clone(), json!(holders));
        }
        routed.sort();
        routed.dedup();
        routed.truncate(bilibi_notifications::MAX_RECIPIENTS);
        let previous=tx.sql().query_opt("SELECT detail->'seats' FROM base_workflow_approval_events WHERE tenant_id=$1 AND request_id=$2 AND event IN ('routed','reassigned') AND detail->>'stage'=$3 ORDER BY id DESC LIMIT 1",&[&tenant,&id,&stage.key]).await?.and_then(|r|r.get::<_,Option<Value>>(0));
        let mut seats = previous
            .clone()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        // Someone who already decided leaves the other seats' holders without any change in responsibility.
        let distinct_stages = policy.distinct_stages || case.distinct_stages;
        let mut decided = std::collections::BTreeSet::new();
        for row in tx.sql().query("SELECT identities FROM base_workflow_approval_decisions WHERE tenant_id=$1 AND request_id=$2 AND ($3 OR stage_key=$4)",&[&tenant,&id,&distinct_stages,&stage.key]).await? {
            decided.extend(serde_json::from_value::<ApprovalIdentities>(row.get(0)).map_err(|_|Error::Invalid)?.accounts);
        }
        if previous.is_none()
            || seat_routes.iter().any(|(key, now)| {
                let before = seats.get(key).and_then(Value::as_array).map(|holders| {
                    json!(holders
                        .iter()
                        .filter(|a| a.as_i64().is_none_or(|a| !decided.contains(&a)))
                        .collect::<Vec<_>>())
                });
                before.as_ref() != Some(now)
            })
        {
            seats.extend(seat_routes);
            let route_scope = scope.clone();
            let stage_key = stage.key.clone();
            let old_route = saved.routing_version;
            let evidence = routed.clone();
            tx.mutate(move |sql|Box::pin(async move {
                sql.execute("UPDATE base_workflow_approval_requests SET routing_version=routing_version+1,version=version+1 WHERE tenant_id=$1 AND id=$2",&[&tenant,&id]).await?;
                let mut changes=vec![updated("workflow.approval_request",id,json!({"routing_version":old_route}),json!({"routing_version":old_route+1}))];
                event(sql,&route_scope,id,"reassigned",json!({"stage":stage_key,"recipients":evidence,"seats":seats,"reason":"Live approval responsibility changed."}),&mut changes).await?;
                Ok(((),changes))
            })).await?;
            if !routed.is_empty() {
                self.approval
                    .notices
                    .as_ref()
                    .ok_or(Error::Internal)?
                    .notify(
                        &mut tx,
                        &scope,
                        &routed,
                        &bilibi_notifications::Notice::new("Waiting for your approval")
                            .body("Approval responsibility changed. Review your waiting approvals.")
                            .url(format!("/workflow/approvals/{id}"))
                            .email(crate::approval_email::EmailReason::Reassigned.kind(), id),
                    )
                    .await?;
            }
        }
        let saved = request(
            &tx.sql()
                .query_one(
                    "SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id],
                )
                .await?,
        )?;
        for (seat, escalated, escalate, notice_key) in due {
            let selector = if escalate || escalated {
                seat.escalation.as_ref().ok_or(Error::Invalid)?
            } else {
                &seat.selector
            };
            let recipients = self
                .approval_recipients(
                    tx.sql(),
                    &scope,
                    RecipientContext {
                        case: &case,
                        subject: &subject,
                        facts: &facts,
                        saved: &saved,
                        seat,
                        selector,
                        allow_preparer: policy.allow_preparer && case.allow_preparer,
                        distinct_stages: policy.distinct_stages || case.distinct_stages,
                    },
                )
                .await?;
            let saved_id = saved.id;
            let stage_key = stage.key.clone();
            let seat_key = seat.key.clone();
            let route = saved.routing_version;
            let notice_scope = scope.clone();
            let key = notice_key.clone();
            let notice=tx.mutate(move |sql|Box::pin(async move {
                let receipt=sql.query_opt("INSERT INTO base_workflow_approval_notices(tenant_id,request_id,stage_key,seat_key,routing_version,notice_key) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING RETURNING id",&[&tenant,&saved_id,&stage_key,&seat_key,&route,&key]).await?;
                let mut changes=Vec::new();
                let inserted=if let Some(row)=receipt {let receipt:i64=row.get(0);changes.push(change("workflow.approval_notice",receipt,json!({"request":saved_id,"notice":key,"stage":stage_key,"seat":seat_key})));true}else{changes.push(change("workflow.approval_maintenance",saved_id,json!({"notice_already_recorded":true})));false};
                if inserted&&escalate {
                    sql.execute("UPDATE base_workflow_approval_requests SET routing_version=routing_version+1,version=version+1 WHERE tenant_id=$1 AND id=$2",&[&tenant,&saved_id]).await?;
                    changes.push(updated("workflow.approval_request",saved_id,json!({"routing_version":route}),json!({"routing_version":route+1})));
                    event(sql,&notice_scope,saved_id,"escalated",json!({"stage":stage_key,"seat":seat_key,"previous_routing_version":route}),&mut changes).await?;
                }
                Ok((inserted,changes))
            })).await?;
            if notice && !recipients.is_empty() {
                self.approval
                    .notices
                    .as_ref()
                    .ok_or(Error::Internal)?
                    .notify(
                        &mut tx,
                        &scope,
                        &recipients,
                        &bilibi_notifications::Notice::new("Waiting for your approval")
                            .body("Review your waiting approvals.")
                            .url(format!("/workflow/approvals/{id}"))
                            .icon("check")
                            .email(
                                if escalate {
                                    crate::approval_email::EmailReason::Escalated
                                } else {
                                    crate::approval_email::EmailReason::Reminder
                                }
                                .kind(),
                                id,
                            ),
                    )
                    .await?;
            }
        }
        tx.commit().await
    }
}

inventory::submit! {bilibi_module_registry::Contribution::new(bilibi_authz::VOCABULARY,"workflow.approval.maintenance.vocabulary",bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&bilibi_authz::VocabularyContribution{domains:&[],verbs:&["maintain"],capabilities:&[bilibi_authz::CapabilityDefinition::tenant(MAINTAIN).describe("Maintain waiting workflow approvals")],roles:&[],system_principals:&[bilibi_authz::SystemPrincipalDefinition{name:PRINCIPAL,capabilities:&[MAINTAIN]}]})}
