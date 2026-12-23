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
    invalid, lock_writable, store, Capture, Channel, Consent, Contact, Decision, DecisionInput,
    NewAddress, Source, WriteError, WriteResult, PORTAL_MANAGE, PURPOSES,
};
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_tenancy::{PortalScope, Scope};
use tokio_postgres::{GenericClient, IsolationLevel, Transaction};

const PORTAL_EVIDENCE: &str = "given through the portal";

/// One consent decision a signed-in portal customer records for themselves.
/// The person is always derived from [`PortalScope::person`], the sending
/// company from the tenant's primary company, `source` is `Source::Portal`,
/// and `captured_on` is `Capture::Web`.
#[derive(Clone, Debug)]
pub struct PortalDecisionInput {
    pub purpose: String,
    pub channel: Channel,
    pub granted: bool,
}

#[derive(Clone, Debug)]
pub struct PortalDecision {
    pub purpose: String,
    pub channel: Channel,
    pub version: i32,
    pub granted: bool,
    pub recorded_at: jiff::Timestamp,
    pub source: Source,
    pub captured_on: Capture,
}

#[derive(Clone, Debug)]
pub struct PortalStanding {
    pub current: Vec<PortalDecision>,
    pub default: NewAddress,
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

async fn primary_read<'a>(
    consent: &Consent,
    db: &'a mut Db,
    portal: &PortalScope,
) -> Result<(Transaction<'a>, PortalScope, i64)> {
    let client = db.get_mut_to_read().await?;
    let tx = (**client)
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await?;
    let portal = match live(consent, &tx, portal).await {
        Ok(portal) => portal,
        Err(Error::Forbidden) => {
            tx.commit().await?;
            return Err(Error::Forbidden);
        }
        Err(error) => return Err(error),
    };
    match bilibi_company::primary_company(&tx, portal.scope().tenant()).await? {
        Some(company) => Ok((tx, portal, company.id.get())),
        None => {
            tx.commit().await?;
            Err(Error::NotFound)
        }
    }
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

    /// The signed-in portal customer's latest decision per purpose and
    /// channel under the primary sending company, plus the tenant's default.
    /// Re-seals `portal` and requires `core.consent.portal.manage`.
    pub async fn portal_for_person(
        &self,
        db: &mut Db,
        portal: &PortalScope,
    ) -> Result<PortalStanding> {
        let (tx, portal, company_id) = primary_read(self, db, portal).await?;
        let scope = portal.scope();
        let current = store::current_for_person(&tx, scope, company_id, portal.person()).await?;
        let default = self.default(&tx, scope).await?;
        tx.commit().await?;
        Ok(PortalStanding {
            current: current
                .into_iter()
                .map(|entry| PortalDecision {
                    purpose: entry.purpose,
                    channel: entry.channel,
                    version: entry.version,
                    granted: entry.granted,
                    recorded_at: entry.recorded_at,
                    source: entry.source,
                    captured_on: entry.captured_on,
                })
                .collect(),
            default,
        })
    }

    /// Every version of the signed-in portal customer's own decisions, oldest
    /// first, optionally filtered by purpose or channel, under the tenant's
    /// primary sending company.
    /// Re-seals `portal` and requires `core.consent.portal.manage`.
    pub async fn portal_history(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        purpose: Option<&str>,
        channel: Option<Channel>,
    ) -> Result<Vec<PortalDecision>> {
        let (tx, portal, company_id) = primary_read(self, db, portal).await?;
        let history = store::history(
            &tx,
            portal.scope(),
            company_id,
            portal.person(),
            purpose,
            channel,
        )
        .await?;
        tx.commit().await?;
        Ok(history
            .into_iter()
            .map(|entry| PortalDecision {
                purpose: entry.purpose,
                channel: entry.channel,
                version: entry.version,
                granted: entry.granted,
                recorded_at: entry.recorded_at,
                source: entry.source,
                captured_on: entry.captured_on,
            })
            .collect())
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
        let company_id = bilibi_company::lock_primary_company(tx, &scope)
            .await?
            .ok_or(WriteError::NotFound)?
            .id
            .get();
        lock_writable(tx, &scope, company_id, true).await?;
        let mut errors = Vec::new();
        self.purpose(tx.sql(), &scope, &input.purpose, &mut errors)
            .await?;
        invalid(errors)?;
        self.lock_purpose(tx, &scope, &input.purpose).await?;
        bilibi_user::customer_account(tx.sql(), &scope, scope.user(), true)
            .await?
            .ok_or(Error::Unauthorized)?;
        let portal = live(self, tx.sql(), &portal).await?;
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
            evidence: Some(PORTAL_EVIDENCE.into()),
        };
        Ok(store::record(tx, &scope, &decision).await?)
    }
}
