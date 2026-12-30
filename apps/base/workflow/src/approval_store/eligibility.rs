//! Who may sit at a stage: identities, exclusions and selectors.
use super::*;

impl Engine {
    pub(crate) async fn approval_identities(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
    ) -> Result<ApprovalIdentities> {
        if scope.user() <= 0 || scope.principal().is_some() || scope.channel() == Channel::Job {
            return Err(Error::Forbidden);
        }
        let mut ids = ApprovalIdentities::default();
        ids.accounts.insert(scope.user());
        if let Some(person) = scope.actor().person() {
            ids.people.insert(person.get());
        }
        if let Some(operator) = scope.impersonator() {
            ids.accounts.insert(operator.user());
            if let Some(person) = self
                .authentication
                .account_identity(sql, scope, operator.user())
                .await?
                .person
            {
                ids.people.insert(person.get());
            }
        }
        Ok(ids)
    }
    pub(super) async fn account_ids(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        account: i64,
    ) -> Result<ApprovalIdentities> {
        let account_proof = self
            .authentication
            .account_identity(sql, scope, account)
            .await?;
        let mut ids = ApprovalIdentities::default();
        ids.accounts.insert(account);
        if let Some(p) = account_proof.person {
            ids.people.insert(p.get());
        }
        Ok(ids)
    }
    pub(super) async fn prove_subject_identities(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        facts: &mut ApprovalSubject,
    ) -> Result<()> {
        for account in facts.preparers.accounts.clone() {
            match self.account_ids(sql, scope, account).await {
                Ok(ids) => facts.preparers.extend(&ids),
                Err(Error::Unauthorized | Error::NotFound | Error::Forbidden) => {}
                Err(e) => return Err(e),
            }
        }
        for account in facts.beneficiaries.accounts.clone() {
            facts
                .beneficiaries
                .extend(&self.account_ids(sql, scope, account).await?);
        }
        Ok(())
    }

    pub(super) async fn excluded(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        request: &ApprovalRequest,
    ) -> Result<ApprovalIdentities> {
        let mut ids = ApprovalIdentities::default();
        for row in sql.query("SELECT kind,identity_id FROM base_workflow_approval_participants WHERE tenant_id=$1 AND request_id=$2",&[&scope.tenant(),&request.id]).await? {
            if row.get::<_,String>(0)=="account" {ids.accounts.insert(row.get(1));} else {ids.people.insert(row.get(1));}
        }
        Ok(ids)
    }
    pub(super) async fn matches_selector(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        case: &ApprovalCase,
        subject: &crate::Subject,
        selector: &ApprovalSelector,
        account: i64,
    ) -> Result<bool> {
        match selector {
            ApprovalSelector::Capability => Ok(true),
            ApprovalSelector::Person { account: expected } => Ok(account == *expected),
            ApprovalSelector::Role { id } => {
                bilibi_authz::has_effective_role(sql, scope, *id, account).await
            }
            ApprovalSelector::Relationship { key } => {
                self.adapter(case.key)?
                    .relationship(sql, scope, subject, key, account)
                    .await
            }
        }
    }
    // Outer Option is eligibility; inner Option carries one-hop cover evidence.
    pub(super) async fn eligible(
        &self,
        sql: &Transaction<'_>,
        scope: &Scope,
        context: Eligibility<'_>,
        seat: &ApprovalSeat,
        identities: &ApprovalIdentities,
    ) -> Result<Option<Option<(i64, i64, i64)>>> {
        let Eligibility {
            case,
            subject,
            facts,
            excluded,
            escalated,
            allow_preparer,
        } = context;
        if !bilibi_authz::decide(sql, scope, &seat.capability)
            .await?
            .allowed
        {
            return Ok(None);
        }
        // Beneficiaries are a hard floor even where preparer overlap is allowed.
        if identities.overlaps(&facts.beneficiaries)
            || (!allow_preparer && identities.overlaps(excluded))
        {
            return Ok(None);
        }
        let selector = if escalated {
            seat.escalation.as_ref().ok_or(Error::Invalid)?
        } else {
            &seat.selector
        };
        if self
            .matches_selector(sql, scope, case, subject, selector, scope.user())
            .await?
        {
            return Ok(Some(None));
        }
        if !seat.delegation || !case.delegation {
            return Ok(None);
        }
        let candidates=sql.query("SELECT id,version,grantor FROM base_workflow_approval_delegations WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 AND delegate=$4 AND revoked_at IS NULL AND starts_at<=now() AND ends_at>now() ORDER BY id LIMIT 100",&[&scope.tenant(),&facts.company,&case.key,&scope.user()]).await?;
        for row in candidates {
            let grantor: i64 = row.get(2);
            let identity = self
                .authentication
                .account_identity(sql, scope, grantor)
                .await?;
            if !self
                .adapter(case.key)?
                .candidate(sql, scope, subject, facts.company, grantor, &identity)
                .await?
            {
                continue;
            }
            let ids = self.account_ids(sql, scope, grantor).await?;
            if ids.overlaps(&facts.beneficiaries) || (!allow_preparer && ids.overlaps(excluded)) {
                continue;
            }
            if !bilibi_authz::effective_capabilities_of(sql, scope, grantor)
                .await?
                .allowed
                .contains(seat.capability.as_str())
            {
                continue;
            }
            if self
                .matches_selector(sql, scope, case, subject, selector, grantor)
                .await?
            {
                return Ok(Some(Some((row.get(0), row.get(1), grantor))));
            }
        }
        Ok(None)
    }
}
