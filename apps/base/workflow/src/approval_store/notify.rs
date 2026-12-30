//! Who is told about a stage, and telling them.
use super::*;

impl Engine {
    pub(super) async fn approval_recipients(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        c: RecipientContext<'_>,
    ) -> Result<Vec<i64>> {
        let adapter = self.adapter(c.case.key)?;
        let mut excluded = self.excluded(sql, scope, c.saved).await?;
        excluded.extend(&c.facts.beneficiaries);
        let prior=sql.query("SELECT identities,stage_key FROM base_workflow_approval_decisions WHERE tenant_id=$1 AND request_id=$2",&[&scope.tenant(),&c.saved.id]).await?.into_iter().map(|r|Ok((serde_json::from_value::<ApprovalIdentities>(r.get(0)).map_err(|_|Error::Invalid)?,r.get::<_,String>(1)))).collect::<Result<Vec<_>>>()?;
        let mut recipients = Vec::new();
        let mut after = 0_i64;
        loop {
            let candidates =
                bilibi_authz::holder_page(sql, scope, after, &c.seat.capability, 100).await?;
            for account in &candidates {
                after = *account;
                let identity = match self
                    .authentication
                    .account_identity(sql, scope, *account)
                    .await
                {
                    // Approvals go to staff only: a customer never holds a
                    // staff capability, whatever its grants say (ADR 16).
                    Ok(i) if i.kind == bilibi_tenancy::AccountKind::Staff => i,
                    Ok(_) | Err(Error::Unauthorized | Error::NotFound | Error::Forbidden) => {
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if !adapter
                    .candidate(sql, scope, c.subject, c.facts.company, *account, &identity)
                    .await?
                {
                    continue;
                }
                let mut own = ApprovalIdentities::default();
                own.accounts.insert(*account);
                if let Some(person) = identity.person {
                    own.people.insert(person.get());
                }
                let mut responsibility = Vec::new();
                if self
                    .matches_selector(sql, scope, c.case, c.subject, c.selector, *account)
                    .await?
                {
                    responsibility.push(own.clone());
                }
                if c.case.delegation && c.seat.delegation {
                    let covers=sql.query("SELECT grantor FROM base_workflow_approval_delegations WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 AND delegate=$4 AND revoked_at IS NULL AND starts_at<=now() AND ends_at>now() ORDER BY id LIMIT 100",&[&scope.tenant(),&c.facts.company,&c.case.key,account]).await?;
                    for cover in covers {
                        let grantor: i64 = cover.get(0);
                        let identity = match self
                            .authentication
                            .account_identity(sql, scope, grantor)
                            .await
                        {
                            Ok(i) => i,
                            Err(Error::Unauthorized | Error::NotFound | Error::Forbidden) => {
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                        if !bilibi_authz::effective_capabilities_of(sql, scope, grantor)
                            .await?
                            .allowed
                            .contains(c.seat.capability.as_str())
                            || !adapter
                                .candidate(
                                    sql,
                                    scope,
                                    c.subject,
                                    c.facts.company,
                                    grantor,
                                    &identity,
                                )
                                .await?
                            || !self
                                .matches_selector(
                                    sql, scope, c.case, c.subject, c.selector, grantor,
                                )
                                .await?
                        {
                            continue;
                        }
                        let mut ids = own.clone();
                        ids.accounts.insert(grantor);
                        if let Some(person) = identity.person {
                            ids.people.insert(person.get());
                        }
                        responsibility.push(ids);
                    }
                }
                if responsibility.iter().any(|ids| {
                    !ids.overlaps(&c.facts.beneficiaries)
                        && (c.allow_preparer || !ids.overlaps(&excluded))
                        && !prior.iter().any(|(previous, stage)| {
                            (stage == &c.saved.stages[c.saved.stage_index].key || c.distinct_stages)
                                && previous.overlaps(ids)
                        })
                }) {
                    recipients.push(*account);
                }
                if recipients.len() >= bilibi_notifications::MAX_RECIPIENTS {
                    break;
                }
            }
            if candidates.len() < 100 || recipients.len() >= bilibi_notifications::MAX_RECIPIENTS {
                break;
            }
        }
        Ok(recipients)
    }
    pub(super) async fn notify_approval_stage_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        subject: &crate::Subject,
        facts: &ApprovalSubject,
        id: i64,
    ) -> Result<()> {
        let case = self.approval_case(key)?;
        let row = tx
            .sql()
            .query_one(
                "SELECT * FROM base_workflow_approval_requests WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &id],
            )
            .await?;
        let saved = request(&row)?;
        if saved.state != "awaiting" {
            return Ok(());
        }
        let stage = saved.stages.get(saved.stage_index).ok_or(Error::Invalid)?;
        let case = saved.enforce(case)?;
        let (_, policy) = self.request_policy(tx.sql(), scope, &saved, &case).await?;
        let mut recipients = Vec::new();
        let mut seat_routes = serde_json::Map::new();
        for seat in &stage.seats {
            let mut holders = self
                .approval_recipients(
                    tx.sql(),
                    scope,
                    RecipientContext {
                        case: &case,
                        subject,
                        facts,
                        saved: &saved,
                        seat,
                        selector: &seat.selector,
                        allow_preparer: policy.allow_preparer && case.allow_preparer,
                        distinct_stages: policy.distinct_stages || case.distinct_stages,
                    },
                )
                .await?;
            holders.sort();
            holders.dedup();
            recipients.extend(&holders);
            seat_routes.insert(seat.key.clone(), json!(holders));
        }
        recipients.sort();
        recipients.dedup();
        recipients.truncate(bilibi_notifications::MAX_RECIPIENTS);
        let tenant = scope.tenant();
        let stage = stage.key.clone();
        let routing = saved.routing_version;
        let route_scope = scope.clone();
        let route_recipients = recipients.clone();
        let seat_routes = Value::Object(seat_routes);
        let receipt=tx.mutate(move |sql|Box::pin(async move{
            let row=sql.query_opt("INSERT INTO base_workflow_approval_notices(tenant_id,request_id,stage_key,seat_key,routing_version,notice_key) VALUES($1,$2,$3,'aggregate',$4,'activated') ON CONFLICT DO NOTHING RETURNING id",&[&tenant,&id,&stage,&routing]).await?;
            if let Some(row)=row {let receipt:i64=row.get(0);let mut changes=vec![change("workflow.approval_notice",receipt,json!({"request":id,"stage":stage,"notice":"activated"}))];event(sql,&route_scope,id,"routed",json!({"stage":stage,"recipients":route_recipients,"seats":seat_routes}),&mut changes).await?;Ok((true,changes))}
            else{Ok((false,vec![change("workflow.approval_notice_replay",id,json!({"request":id,"stage":stage}))]))}
        })).await?;
        if receipt && !recipients.is_empty() {
            self.approval
                .notices
                .as_ref()
                .ok_or(Error::Internal)?
                .notify(
                    tx,
                    scope,
                    &recipients,
                    &bilibi_notifications::Notice::new("Waiting for your approval")
                        .body("Review your waiting approvals.")
                        .url(format!("/workflow/approvals/{id}"))
                        .icon("check")
                        .email(crate::approval_email::EmailReason::Activated.kind(), id),
                )
                .await?;
        }
        Ok(())
    }
}
