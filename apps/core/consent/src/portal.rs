//! Customer-scoped `PortalScope` door for `core/consent` (issue #1031).
//!
//! Lets a signed-in portal customer read their own consent standing and
//! decision history, read active consent purposes, and record their own
//! per-purpose, per-channel decisions against the tenant's primary sending
//! company. Every call re-seals the `PortalScope`, checks `PORTAL_MANAGE`
//! through `authorize_portal`, and derives `person_id` exclusively from
//! `PortalScope::person()`. Writes run in the caller's `MutationTransaction`
//! opened with `PortalScope::mutation_context` and audit as the customer
//! (`actor_role = customer`) with `Source::Portal` and `Capture::Web`.
use crate::{
    invalid, lock_writable, model, store, Capture, Channel, Consent, Contact, Decision,
    DecisionInput, Source, Standing, WriteError, WriteResult, PORTAL_MANAGE, PURPOSES,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_tenancy::{PortalScope, ReadClient, Scope};
use tokio_postgres::GenericClient;

/// One consent decision a signed-in portal customer records for themselves.
/// The person is always derived from [`PortalScope::person`], the sending
/// company from the tenant's primary company, `source` is `Source::Portal`,
/// and `captured_on` is `Capture::Web`.
#[derive(Clone, Debug)]
pub struct PortalDecisionInput {
    pub purpose: String,
    pub channel: Channel,
    pub granted: bool,
    pub evidence: Option<String>,
}

/// Re-proves the customer session, confirms the same Person still stands, and
/// authorizes `PORTAL_MANAGE`.
async fn live(
    consent: &Consent,
    client: &(impl GenericClient + Sync),
    portal: &PortalScope,
) -> Result<PortalScope> {
    let live = PortalScope::seal(consent.fresh(client, portal.scope()).await?)?;
    if live.person() != portal.person() {
        return Err(Error::Unauthorized);
    }
    bilibi_authz::authorize_portal(client, &live, PORTAL_MANAGE).await?;
    Ok(live)
}

async fn primary_company(client: &dyn ReadClient, scope: &Scope) -> Result<i64> {
    bilibi_company::primary_company(client, scope.tenant())
        .await?
        .map(|company| company.id.get())
        .ok_or(Error::NotFound)
}

fn check_context(tx: &MutationTransaction<'_>, scope: &Scope) -> Result<()> {
    let context = tx.context();
    if context.tenant != scope.tenant()
        || context.actor.kind != "user"
        || context.actor.id != scope.user().to_string()
        || context.actor_role.as_deref() != Some("customer")
        || context.impersonator.is_some()
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

impl Consent {
    /// Active consent purposes for a signed-in portal customer.
    /// Re-seals `portal` and requires `core.consent.portal.manage`.
    pub async fn portal_purposes(
        &self,
        db: &Db,
        portal: &PortalScope,
    ) -> Result<Vec<bilibi_ui::Choice>> {
        let client = db.get().await?;
        let portal = live(self, &**client, portal).await?;
        self.picklists
            .choices(&**client, portal.scope(), PURPOSES, None)
            .await
    }

    /// The signed-in portal customer's own consent standing (latest decision
    /// per purpose and channel, active person-level suppressions, and the
    /// tenant's default) under the tenant's primary sending company.
    /// Re-seals `portal` and requires `core.consent.portal.manage`.
    pub async fn portal_for_person(&self, db: &Db, portal: &PortalScope) -> Result<Standing> {
        let client = db.get().await?;
        let portal = live(self, &**client, portal).await?;
        let scope = portal.scope();
        let company_id = primary_company(&**client, scope).await?;
        Ok(Standing {
            current: store::current_for_person(&**client, scope, company_id, portal.person())
                .await?,
            suppressions: store::active_for_person(&**client, scope, company_id, portal.person())
                .await?,
            default: self.default(&**client, scope).await?,
        })
    }

    /// Every version of the signed-in portal customer's own decisions, oldest
    /// first, optionally filtered by purpose or channel, under the tenant's
    /// primary sending company.
    /// Re-seals `portal` and requires `core.consent.portal.manage`.
    pub async fn portal_history(
        &self,
        db: &Db,
        portal: &PortalScope,
        purpose: Option<&str>,
        channel: Option<Channel>,
    ) -> Result<Vec<Decision>> {
        let client = db.get().await?;
        let portal = live(self, &**client, portal).await?;
        let scope = portal.scope();
        let company_id = primary_company(&**client, scope).await?;
        store::history(
            &**client,
            scope,
            company_id,
            portal.person(),
            purpose,
            channel,
        )
        .await
    }

    /// Records a signed-in portal customer's own per-purpose, per-channel
    /// decision in the caller's transaction (`PortalScope::mutation_context`),
    /// targeting the tenant's primary sending company, audited as the customer
    /// (`actor_role = customer`) with `Source::Portal` and `Capture::Web`.
    /// Re-seals `portal` and requires `core.consent.portal.manage`.
    pub async fn portal_record_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        portal: &PortalScope,
        input: &PortalDecisionInput,
    ) -> WriteResult<Decision> {
        let portal = live(self, tx.sql(), portal).await?;
        let scope = portal.scope().clone();
        check_context(tx, &scope)?;
        let company_id = match primary_company(tx.sql(), &scope).await {
            Ok(id) => id,
            Err(Error::NotFound) => return Err(WriteError::NotFound),
            Err(error) => return Err(error.into()),
        };
        lock_writable(tx, &scope, company_id, true).await?;
        let mut errors = Vec::new();
        self.purpose(tx.sql(), &scope, &input.purpose, &mut errors)
            .await?;
        let evidence = model::evidence(input.evidence.as_deref()).unwrap_or_else(|e| {
            errors.push(e);
            None
        });
        invalid(errors)?;
        self.lock_purpose(tx, &scope, &input.purpose).await?;
        let decision = DecisionInput {
            company_id,
            contact: Contact {
                person: Some(portal.person()),
                address: None,
            },
            purpose: input.purpose.clone(),
            channel: input.channel,
            granted: input.granted,
            source: Source::Portal,
            captured_on: Capture::Web,
            evidence,
        };
        Ok(store::record(tx, &scope, &decision).await?)
    }
}
