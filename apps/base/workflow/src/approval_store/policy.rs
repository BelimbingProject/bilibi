//! Publication, withdrawal and the policy that governs a particular round.
use super::*;

impl Engine {
    pub(super) async fn policy_lock(
        sql: &Transaction<'_>,
        scope: &Scope,
        company: i64,
        case: &str,
        exclusive: bool,
    ) -> Result<()> {
        let key = format!("workflow.approval:{}:{company}:{case}", scope.tenant());
        let query = if exclusive {
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))"
        } else {
            "SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))"
        };
        sql.query_one(query, &[&key]).await?;
        Ok(())
    }
    pub(crate) fn approval_is_optional(&self, case: &str) -> Result<bool> {
        Ok(self.adapter(case)?.optional_approval(case))
    }

    async fn policy_version(
        sql: &Transaction<'_>,
        scope: &Scope,
        company: i64,
        case: &str,
        id: i64,
    ) -> Result<ApprovalPolicy> {
        let row = sql
            .query_opt(
                "SELECT policy FROM base_workflow_approval_policies
             WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 AND id=$4",
                &[&scope.tenant(), &company, &case, &id],
            )
            .await?
            .ok_or(Error::Invalid)?;
        serde_json::from_value(row.get(0)).map_err(|_| Error::Invalid)
    }

    pub(super) async fn current_policy(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        company: i64,
        case: &str,
    ) -> Result<Option<(i64, ApprovalPolicy)>> {
        let settings = self.approval.settings.as_ref().ok_or(Error::Internal)?;
        let pointer = settings
            .get(
                sql,
                scope,
                bilibi_settings::Target::Company(company.try_into().map_err(|_| Error::Invalid)?),
                &policy_key(case),
            )
            .await?;
        // A stored null, inherited value or dangling reference is never permission
        // to finish work. Only a missing override with no source means "off".
        if pointer.source.is_none() {
            return Ok(None);
        }
        if !pointer.overridden {
            return Err(Error::Invalid);
        }
        let id = pointer
            .value
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or(Error::Invalid)?;
        Ok(Some((
            id,
            Self::policy_version(sql, scope, company, case, id).await?,
        )))
    }

    // All readers, votes and background work use the same controls. The caller
    // has already combined the original and current owner floors via enforce.
    pub(super) async fn request_policy(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        saved: &ApprovalRequest,
        case: &ApprovalCase,
    ) -> Result<(i64, ApprovalPolicy)> {
        let optional = self.approval_is_optional(case.key)?;
        let live = match self
            .current_policy(sql, scope, saved.company, case.key)
            .await?
        {
            Some((id, policy)) if id == saved.policy_id => {
                policy.validate(case)?;
                return Ok((id, policy));
            }
            None if !optional => return Err(Error::NotFound),
            other => other,
        };
        let mut policy =
            Self::policy_version(sql, scope, saved.company, case.key, saved.policy_id).await?;
        policy.validate(case)?;
        if let Some((_, current)) = &live {
            current.validate(case)?;
        }
        let replacements = if optional {
            sql.query(
                "SELECT replacement.id, replacement.policy
                 FROM base_workflow_approval_policies original
                 JOIN base_workflow_approval_policies replacement
                   ON replacement.tenant_id = original.tenant_id
                  AND replacement.company_id = original.company_id
                  AND replacement.case_key = original.case_key
                  AND replacement.version > original.version
                 WHERE original.tenant_id=$1 AND original.company_id=$2
                   AND original.case_key=$3 AND original.id=$4
                 ORDER BY replacement.version",
                &[&scope.tenant(), &saved.company, &case.key, &saved.policy_id],
            )
            .await?
            .into_iter()
            .map(|row| {
                let replacement = serde_json::from_value(row.get(1)).map_err(|_| Error::Invalid)?;
                Ok((row.get(0), replacement))
            })
            .collect::<Result<Vec<_>>>()?
        } else {
            live.into_iter().collect()
        };
        let mut control_id = saved.policy_id;
        for (id, replacement) in replacements {
            policy.allow_preparer &= replacement.allow_preparer;
            policy.distinct_stages |= replacement.distinct_stages;
            policy.approval_reason |= replacement.approval_reason;
            control_id = id;
        }
        Ok((control_id, policy))
    }

    pub async fn approval_policy(
        &self,
        db: &mut Db,
        scope: &Scope,
        case: &str,
        company: i64,
    ) -> Result<(i64, ApprovalPolicy)> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let result = self.approval_policy_on(&sql, scope, case, company).await?;
        sql.commit().await?;
        result.ok_or(Error::NotFound)
    }

    pub(crate) async fn editor_policy(
        &self,
        db: &mut Db,
        scope: &Scope,
        case: &ApprovalCase,
        company: i64,
    ) -> Result<(i64, ApprovalPolicy)> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let result = self
            .approval_policy_on(&sql, scope, case.key, company)
            .await?
            .unwrap_or_else(|| (0, (case.default_policy)(case)));
        sql.commit().await?;
        Ok(result)
    }

    pub(crate) async fn approval_policy_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        case: &str,
        company: i64,
    ) -> Result<Option<(i64, ApprovalPolicy)>> {
        let scope = self.live(sql, scope).await?;
        let declaration = self.approval_case(case)?;
        bilibi_authz::authorize_key(sql, &scope, declaration.policy_capability).await?;
        self.adapter(case)?
            .authorize_company(sql, &scope, company, ApprovalAccess::Policy)
            .await?;
        self.current_policy(sql, &scope, company, case).await
    }

    /// The published rules a new submission must use. Holds the shared
    /// pointer lock through the owner write. Missing rules refuse submission.
    pub async fn approval_submission_policy_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        case: &str,
        company: i64,
    ) -> Result<(i64, ApprovalPolicy)> {
        self.optional_approval_submission_policy_on(sql, scope, case, company)
            .await?
            .ok_or(Error::NotFound)
    }

    /// Only an opted-in case with no published rule returns None. After locking
    /// the owner record and excluding pending requests, the owner may then finish
    /// it on this transaction, recording the person from the sealed scope.
    pub async fn optional_approval_submission_policy_on(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        case: &str,
        company: i64,
    ) -> Result<Option<(i64, ApprovalPolicy)>> {
        let scope = self.live(sql, scope).await?;
        // A job may check the rule for its user. Submitting still requires approval_identities.
        if scope.user() <= 0 || scope.principal().is_some() {
            return Err(Error::Forbidden);
        }
        let declaration = self.approval_case(case)?;
        let adapter = self.adapter(case)?;
        adapter
            .authorize_company(sql, &scope, company, ApprovalAccess::Submit)
            .await?;
        Self::policy_lock(sql, &scope, company, case, false).await?;
        let current = self.current_policy(sql, &scope, company, case).await?;
        if let Some((_, policy)) = &current {
            policy.validate(&declaration)?;
        } else if !adapter.optional_approval(case) {
            return Err(Error::NotFound);
        }
        Ok(current)
    }

    pub(crate) async fn withdraw_approval_policy_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        case: &'static str,
        company: i64,
        expected: i64,
        reason: &str,
    ) -> Result<()> {
        let engine = self.clone();
        let scope = scope.clone();
        let reason = reason.trim().to_owned();
        tx.coordinate(move |tx| {
            Box::pin(async move {
                engine.writer(tx.context(), &scope, company)?;
                let declaration = engine.approval_case(case)?;
                check_reason(&declaration, &reason, true)?;
                if !engine.approval_is_optional(case)? {
                    return Err(Error::Forbidden);
                }
                Self::policy_lock(tx.sql(), &scope, company, case, true).await?;
                let (id, _) = engine
                    .approval_policy_on(tx.sql(), &scope, case, company)
                    .await?
                    .ok_or(Error::Conflict)?;
                if id != expected {
                    return Err(Error::Conflict);
                }
                engine
                    .approval
                    .settings
                    .as_ref()
                    .ok_or(Error::Internal)?
                    .delete(
                        tx,
                        &scope,
                        bilibi_settings::Target::Company(
                            company.try_into().map_err(|_| Error::Invalid)?,
                        ),
                        &policy_key(case),
                    )
                    .await?;
                tx.record(updated(
                    "workflow.approval_policy",
                    id,
                    json!({"case":case,"company":company,"published":true}),
                    json!({"case":case,"company":company,"published":false,"reason":reason}),
                ))
                .await
            })
        })
        .await
    }

    /// Immutable publication, fenced by the reviewed pointer. Settings contains
    /// only the current id; Workflow owns the single authoritative snapshot.
    pub async fn publish_approval_policy_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        publication: ApprovalPolicyChange<'_>,
    ) -> Result<i64> {
        let ApprovalPolicyChange {
            case,
            company,
            expected,
            policy,
            reason,
        } = publication;
        let engine = self.clone();
        let scope = scope.clone();
        let case = case.to_owned();
        let reason = reason.trim().to_owned();
        tx.coordinate(move |tx| Box::pin(async move {
            engine.writer(tx.context(),&scope,company)?; let scope=engine.live(tx.sql(),&scope).await?;
            let declaration=engine.approval_case(&case)?; check_reason(&declaration,&reason,true)?; policy.validate(&declaration)?;
            bilibi_authz::authorize_key(tx.sql(),&scope,declaration.policy_capability).await?;
            let adapter=engine.adapter(&case)?; adapter.authorize_company(tx.sql(),&scope,company,ApprovalAccess::Policy).await?;
            Self::policy_lock(tx.sql(),&scope,company,&case,true).await?;
            for stage in policy.stages.iter().chain(policy.rules.iter().flat_map(|r|r.stages.iter())) {
                for seat in &stage.seats {
                    for selector in std::iter::once(&seat.selector).chain(seat.escalation.iter()) {
                        match selector {
                            ApprovalSelector::Person{account}=>{engine.account_ids(tx.sql(),&scope,*account).await?;},
                            ApprovalSelector::Role{id}=>{
                                let rows=bilibi_authz::role_page(tx.sql(),&scope,id-1,1).await?;
                                if rows.first().is_none_or(|r|r.id!=*id) {return Err(Error::NotFound);}
                            },
                            _=>{},
                        }
                    }
                }
            }
            let current=engine.current_policy(tx.sql(),&scope,company,&case).await?.map(|(id,_)|id);
            if current != expected { return Err(Error::Conflict); }
            let value=serde_json::to_value(&policy).map_err(|_|Error::Invalid)?;
            let mut canonical=String::new(); crate::process::canonical(&value,&mut canonical);
            use sha2::Digest; let digest=sha2::Sha256::digest(canonical.as_bytes()).iter().map(|b|format!("{b:02x}")).collect::<String>();
            let publish_scope=scope.clone(); let publish_case=case.clone();
            let id=tx.mutate(move |sql| Box::pin(async move {
                let version:i64=sql.query_one("SELECT coalesce(max(version),0)+1 FROM base_workflow_approval_policies WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3",&[&publish_scope.tenant(),&company,&publish_case]).await?.get(0);
                let id:i64=sql.query_one("INSERT INTO base_workflow_approval_policies(tenant_id,company_id,case_key,version,policy,digest,reason,publisher,impersonator) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING id",&[&publish_scope.tenant(),&company,&publish_case,&version,&value,&digest,&reason,&publish_scope.user(),&publish_scope.impersonator().map(|i|i.user())]).await?.get(0);
                Ok((id,vec![change("workflow.approval_policy",id,json!({"case":publish_case,"version":version,"policy":value,"digest":digest,"reason":reason}))]))
            })).await?;
            engine.approval.settings.as_ref().ok_or(Error::Internal)?.put(tx,&scope,bilibi_settings::Target::Company(company.try_into().map_err(|_|Error::Invalid)?),&policy_key(&case),json!(id)).await?;
            Ok(id)
        })).await
    }
}
