//! Dry-run reviews and writes, with same-request record references.
//! Owners validate/lock reference facts and write through the outer audit transaction.
use crate::{DoorError, Error, Handler, MissingCapability, Registry, Result, CONTENT_NOTICE};
use bilibi_database::{Context, Db, MutationBoundary};
use bilibi_party_ids::OrganisationId;
pub use bilibi_session::CredentialHold;
use bilibi_session::Sessions;
use bilibi_settings::Settings;
use bilibi_system::Instance;
use bilibi_tenancy::{
    reaches_work_company, Authentication, Channel, PartyProofs, ProofFuture, ReadClient, Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{future::Future, sync::Arc};
use tokio_postgres::Transaction;

const WORKPLACE_PROOF_BOUNDS: &str = "SET LOCAL lock_timeout = '150ms'";

pub(super) async fn max_operations(settings: &Settings, client: &dyn ReadClient) -> Result<u64> {
    settings
        .get_global(client, "agent_api.plan_max_operations")
        .await?
        .as_u64()
        .ok_or(bilibi_database::Error::Invalid.into())
}

/// How a commit caller presents its review standing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CommitReview {
    /// Reviewed in a browser page, CLI or chat flow. If the agent connection
    /// can skip review and no review card owns this commit, the audit facet
    /// records the connection's permission level.
    #[default]
    Standard,
    /// Committed from an active review card (`review_entries` or browser
    /// review page). Always recorded as reviewed (no direct-save permission facet).
    ReviewedCard,
    /// Explicitly commits without a review card. Hard-refused with
    /// `Error::ReviewRequired` unless the connection's live
    /// permission skips review on initial and final proof.
    WithoutReview,
}

/// Wire input is bounded before handlers run. Ordering and exact JSON types are
/// part of the contract; unknown keys and non-object inputs are refused.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedOperation {
    pub key: String,
    pub input: Value,
}

/// Trusted credential owner output, never deserialize from a request. Binding
/// identifies the OAuth connection (not a rotating access token), or a browser
/// session. Include impersonation identity/session in this opaque binding when
/// supported. The sealed Scope supplies account and party facets separately.
pub struct PlanIdentity {
    pub scope: Scope,
    pub credential_binding: String,
}
/// E5's credential adapter must check revocation/expiry and reprove live account,
/// company and person eligibility on this transaction, holding the relevant
/// credential/eligibility locks until commit. No cached request Scope suffices.
pub trait PlanAuthority: Send + Sync {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity>;
    /// Reproves the caller's identity without taking the credential or session
    /// row hold yet, so `Plans` can acquire caller holds and target account locks
    /// together in canonical `delegated credentials -> sessions` ID order.
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        self.verify(tx)
    }
    /// Identifies the caller's credential or session row to hold alongside
    /// target account locks, given the identity returned by `verify_unheld`.
    fn credential_hold(&self, _identity: &PlanIdentity) -> Option<CredentialHold> {
        None
    }
}

/// A credential owner's identity, proved again and then sealed for another
/// tenant's setup (ADR 36): the platform operator's plan on tenant `tenant`,
/// from the operator's own console or agent connection. The credential and its
/// binding stay the operator's; every preview and commit runs on the setup
/// scope, so Authz admits only that tenant's setup capabilities and the write
/// lands in that tenant's audit trail, attributed to the operator. Build it
/// with [`Plans::tenant_setup`] and pass the scope [`Plans::seal_tenant_setup`]
/// sealed to `commit` and `submit`.
pub struct TenantSetup<'a> {
    inner: &'a dyn PlanAuthority,
    authentication: &'a Authentication,
    tenant: i64,
}
impl TenantSetup<'_> {
    async fn verify_with(
        &self,
        tx: &Transaction<'_>,
        held: bool,
    ) -> bilibi_database::Result<PlanIdentity> {
        let identity = if held {
            self.inner.verify(tx).await?
        } else {
            self.inner.verify_unheld(tx).await?
        };
        let scope = self
            .authentication
            .for_tenant_setup(tx, &identity.scope, self.tenant)
            .await?;
        Ok(PlanIdentity {
            scope,
            credential_binding: identity.credential_binding,
        })
    }
}
impl PlanAuthority for TenantSetup<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(self.verify_with(tx, true))
    }
    fn verify_unheld<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(self.verify_with(tx, false))
    }
    fn credential_hold(&self, identity: &PlanIdentity) -> Option<CredentialHold> {
        self.inner.credential_hold(identity)
    }
}

pub struct Plans {
    boundary: Arc<MutationBoundary>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) settings: Arc<Settings>,
    authentication: Arc<Authentication>,
    pub(crate) parties: Arc<PartyProofs>,
    sessions: Arc<Sessions>,
}

pub(crate) enum PreviewTransaction<'a, 'connection> {
    Plain(&'a mut Transaction<'connection>),
    Mutation(&'a mut bilibi_database::MutationTransaction<'connection>),
}

impl<'connection> PreviewTransaction<'_, 'connection> {
    fn sql(&self) -> &Transaction<'connection> {
        match self {
            Self::Plain(tx) => tx,
            Self::Mutation(tx) => tx.sql(),
        }
    }
}

pub(crate) struct ReviewSettings {
    pub max_operations: u64,
    pub requests_per_minute: u64,
}
impl Plans {
    pub fn new(
        boundary: Arc<MutationBoundary>,
        registry: Arc<Registry>,
        settings: Arc<Settings>,
        authentication: Arc<Authentication>,
        parties: Arc<PartyProofs>,
        sessions: Arc<Sessions>,
    ) -> Self {
        Self {
            boundary,
            registry,
            settings,
            authentication,
            parties,
            sessions,
        }
    }
    async fn verify_plan_identity(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        held: bool,
    ) -> Result<(PlanIdentity, String)> {
        let identity = self
            .workplace_proof(tx, async {
                if held {
                    authority.verify(tx).await.map_err(Error::from)
                } else {
                    authority.verify_unheld(tx).await.map_err(Error::from)
                }
            })
            .await?;
        if scope_binding(scope) != scope_binding(&identity.scope) {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        if scope.agent().map(|agent| agent.permission())
            != identity.scope.agent().map(|agent| agent.permission())
        {
            return Err(bilibi_database::Error::Conflict.into());
        }
        let binding = binding(&identity)?;
        Ok((identity, binding))
    }
    async fn lock_plan_credentials(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        reservations: &crate::PreviewReservations<'_>,
        initial_identity: &PlanIdentity,
        initial_binding: &str,
    ) -> Result<()> {
        let accounts = reservations.take_account_credentials()?;
        let hold = authority.credential_hold(initial_identity);
        if accounts.is_empty() {
            if let Some(hold) = hold.as_ref() {
                self.workplace_proof(tx, async {
                    self.sessions
                        .lock_plan_credentials(tx, &[], Some(hold))
                        .await
                        .map_err(Error::from)
                })
                .await?;
            }
        } else {
            self.sessions
                .lock_plan_credentials(tx, &accounts, hold.as_ref())
                .await?;
        }
        if hold.is_some() {
            let (_, mid_binding) = self
                .verify_plan_identity(tx, scope, authority, true)
                .await?;
            if initial_binding != mid_binding {
                return Err(bilibi_database::Error::Unauthorized.into());
            }
        }
        Ok(())
    }
    fn transaction_context(
        &self,
        scope: &Scope,
        operations: &[PlannedOperation],
        action: impl Into<String>,
    ) -> Result<Context> {
        let mut selected = None;
        let mut selects_tenant = false;
        let mut uses_default = false;
        for operation in operations {
            let registered = self
                .registry
                .operations
                .get(operation.key.as_str())
                .ok_or(Error::UnknownOperation)?;
            let Handler::SafeWrite(owner) = registered.definition.handler else {
                return Err(Error::WritesNotEnabled);
            };
            match owner.transaction_tenant(scope, &operation.input)? {
                Some(tenant) if tenant > 0 => {
                    selects_tenant = true;
                    if selected.is_some_and(|current| current != tenant) {
                        return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                            "operations".into(),
                            vec!["must use one transaction tenant per plan".into()],
                        )])));
                    }
                    selected = Some(tenant);
                }
                Some(_) => return Err(bilibi_database::Error::Invalid.into()),
                None => uses_default = true,
            }
        }
        if selects_tenant && uses_default {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec!["cannot mix tenant-selected and ordinary writes".into()],
            )])));
        }
        let mut context = scope.mutation_context(action);
        if let Some(tenant) = selected {
            context.tenant = tenant;
        }
        Ok(context)
    }
    pub(crate) async fn plan_scope(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        credential_scope: &Scope,
        operations: &[PlannedOperation],
    ) -> Result<Scope> {
        // A tenant-setup scope has no workplace in the tenant it sets up: the
        // setup capabilities are tenant-wide (ADR 36).
        if scope.agent().is_none() || scope.setup_operator().is_some() {
            return Ok(scope.clone());
        }
        // ADR 19: a write needs no desk. A company named on the record (or
        // the session's desk, for a write that acts there) is re-proved so
        // the owner sees it as the plan's workplace; with neither, the plan
        // runs on the tenant and an owner whose record belongs to one
        // company refuses in its own preview.
        let mut workplace = None;
        for op in operations {
            let owner =
                self.registry.operations.get(op.key.as_str()).and_then(
                    |registered| match registered.definition.handler {
                        Handler::SafeWrite(owner) => Some(owner),
                        _ => None,
                    },
                );
            let requested = if owner.is_some_and(|owner| owner.uses_selected_work_company()) {
                if scope.current_company() != credential_scope.current_company() {
                    return Err(bilibi_database::Error::Conflict.into());
                }
                scope.current_company()
            } else {
                if owner.is_some_and(|owner| owner.reduces_agent_permission()) {
                    continue;
                }
                let Some(company) = op
                    .input
                    .get("company_id")
                    .and_then(Value::as_i64)
                    .and_then(|id| OrganisationId::new(id).ok())
                else {
                    continue;
                };
                if !reaches_work_company(tx, scope, company).await? {
                    continue;
                }
                Some(company)
            };
            if workplace.is_some_and(|selected| selected != requested) {
                return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                    "operations".into(),
                    vec!["must use one workplace per plan".into()],
                )])));
            }
            workplace = Some(requested);
        }
        let Some(company) = workplace.unwrap_or_else(|| scope.current_company()) else {
            return Ok(scope.clone());
        };
        self.authentication
            .reprove_work_company(tx, scope, company)
            .await
            .map_err(Error::from)
    }
    pub(crate) async fn workplace_proof<T>(
        &self,
        tx: &Transaction<'_>,
        proof: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tx.batch_execute(WORKPLACE_PROOF_BOUNDS)
            .await
            .map_err(bilibi_database::Error::from)?;
        match proof.await {
            Ok(value) => {
                tx.batch_execute("SET LOCAL lock_timeout = DEFAULT")
                    .await
                    .map_err(bilibi_database::Error::from)?;
                Ok(value)
            }
            Err(Error::Backend(error)) if error.is_retryable_lock_contention() => {
                Err(bilibi_database::Error::Conflict.into())
            }
            Err(error) => Err(error),
        }
    }
    /// `authority`'s plans on `tenant`'s setup, for the platform operator
    /// (ADR 36): see [`TenantSetup`].
    pub fn tenant_setup<'a>(
        &'a self,
        authority: &'a dyn PlanAuthority,
        tenant: i64,
    ) -> TenantSetup<'a> {
        TenantSetup {
            inner: authority,
            authentication: &self.authentication,
            tenant,
        }
    }
    /// Seals `scope` (the operator's, as its door authenticated it) for
    /// `tenant`'s setup on the caller’s unit, for a door to pass to
    /// [`Registry::read`], `commit` or `submit` with [`Plans::tenant_setup`].
    /// Refused unless the scope holds live platform-operator standing and
    /// `tenant` is another live, active tenant.
    pub async fn seal_tenant_setup(&self, db: &Db, scope: &Scope, tenant: i64) -> Result<Scope> {
        self.seal_tenant_setup_for_door(db, scope, tenant)
            .await
            .map_err(DoorError::into_error)
    }
    /// Like [`Plans::seal_tenant_setup`], carrying structured
    /// [`MissingCapability`] context for agent doors (`/mcp` and `/api/v1`).
    pub async fn seal_tenant_setup_for_door(
        &self,
        db: &Db,
        scope: &Scope,
        tenant: i64,
    ) -> std::result::Result<Scope, DoorError> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.authentication
            .for_tenant_setup(&**client, scope, tenant)
            .await
            .map_err(|error| match error {
                bilibi_database::Error::Forbidden => DoorError::missing(
                    MissingCapability::for_tenant_setup(),
                    Error::Backend(bilibi_database::Error::Forbidden),
                ),
                other => DoorError::Other(Error::from(other)),
            })
    }
    /// The installation whose stored role and address the agent doors read.
    pub async fn instance(&self, db: &Db) -> bilibi_database::Result<Instance> {
        let client = db.get().await?;
        Instance::resolve(&self.settings, &**client).await
    }
    pub(crate) async fn review_settings(&self, db: &Db) -> Result<ReviewSettings> {
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        let max_operations = max_operations(&self.settings, &**client).await?;
        let requests_per_minute = self
            .settings
            .get_global(&**client, crate::mcp::REQUESTS_PER_MINUTE)
            .await?
            .as_u64()
            .ok_or(bilibi_database::Error::Invalid)?;
        Ok(ReviewSettings {
            max_operations,
            requests_per_minute,
        })
    }
    pub(crate) fn check_operation_mix(&self, operations: &[PlannedOperation]) -> Result<()> {
        if operations.len() > 1 {
            if let Some(single) = operations.iter().find(|op| {
                self.registry.operations.get(op.key.as_str()).is_some_and(|registered| {
                    matches!(registered.definition.handler, Handler::SafeWrite(owner) if owner.requires_single_step_plan())
                })
            }) {
                return Err(crate::invalid(
                    "operations",
                    format!("Submit {} in a separate single-step plan.", single.key),
                ));
            }
        }
        for op in operations {
            let Some(Handler::SafeWrite(owner)) = self
                .registry
                .operations
                .get(op.key.as_str())
                .map(|registered| &registered.definition.handler)
            else {
                continue;
            };
            let companions = owner.plan_companions();
            if owner.requires_homogeneous_plan()
                && operations
                    .iter()
                    .any(|other| other.key != op.key && !companions.contains(&other.key.as_str()))
            {
                let message = if companions.is_empty() {
                    format!("Submit {} and other operations in separate plans.", op.key)
                } else {
                    format!(
                        "Submit {} only with {}. Use a separate plan for other operations.",
                        op.key,
                        companions.join(", ")
                    )
                };
                return Err(crate::invalid("operations", message));
            }
        }
        if let Some((restricted, owner)) = operations.iter().find_map(|op| {
            let registered = self.registry.operations.get(op.key.as_str())?;
            match registered.definition.handler {
                Handler::SafeWrite(handler) if handler.requires_single_owner_plan() => {
                    Some((op, handler.owner()))
                }
                _ => None,
            }
        }) {
            if operations.iter().any(|op| {
                !self.registry.operations.get(op.key.as_str()).is_some_and(|registered| {
                    matches!(registered.definition.handler, Handler::SafeWrite(handler) if handler.owner() == owner)
                })
            }) {
                return Err(crate::invalid(
                    "operations",
                    format!("Submit {} in a separate plan from other modules' writes.", restricted.key),
                ));
            }
        }
        Ok(())
    }
    pub(crate) async fn shape(
        &self,
        tx: &Transaction<'_>,
        operations: &[PlannedOperation],
    ) -> Result<String> {
        let max = max_operations(&self.settings, tx).await?;
        if operations.is_empty()
            || operations.len() as u64 > max
            || operations
                .iter()
                .any(|op| op.key.len() > 255 || !op.input.is_object())
        {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec!["must be a bounded non-empty list of key/input objects".into()],
            )])));
        }
        if operations.len() > 1
            && operations.iter().any(|op| {
                self.registry.operations.get(op.key.as_str()).is_some_and(|registered| {
                    matches!(registered.definition.handler, Handler::SafeWrite(owner) if owner.reduces_agent_permission())
                })
            })
        {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec!["Change AI permissions or switch tenant or company in a separate plan.".into()],
            )])));
        }
        self.check_operation_mix(operations)?;
        let encoded = canonical(
            &serde_json::to_value(operations).map_err(|_| bilibi_database::Error::Invalid)?,
        )
        .to_string();
        let inline: usize = operations
            .iter()
            .filter_map(|op| {
                match self
                    .registry
                    .operations
                    .get(op.key.as_str())?
                    .definition
                    .handler
                {
                    Handler::SafeWrite(owner) => Some(owner.inline_file_len(&op.input)),
                    _ => None,
                }
            })
            .sum();
        if encoded.len() > 1_048_576 + inline.min(crate::INLINE_FILE_BASE64) {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec!["must fit within 1 MiB, plus at most 8 MiB of inline file content".into()],
            )])));
        }
        Ok(encoded)
    }
    pub(crate) async fn previews(
        &self,
        mut tx: PreviewTransaction<'_, '_>,
        scope: &Scope,
        operations: &[PlannedOperation],
        prepared: &[Option<Value>],
    ) -> Result<(Value, bool, crate::PreviewReservations<'static>)> {
        let mut results = Vec::new();
        let mut valid = true;
        let reservations = crate::PreviewReservations::default();
        for (index, op) in operations.iter().enumerate() {
            let result: std::result::Result<Value, DoorError> = async {
                let references =
                    crate::plan_references::collect(&self.registry, operations, index)?;
                self.preview_one_detailed(
                    &mut tx,
                    scope,
                    op,
                    &references,
                    &reservations,
                    prepared.get(index).and_then(Option::as_ref),
                )
                .await
            }
            .await;
            match result {
                Ok(preview) => {
                    results.push(json!({"index":index,"key":op.key,"valid":true,"preview":preview}))
                }
                Err(DoorError::MissingCapability { details, .. }) => {
                    valid = false;
                    results.push(json!({
                        "index": index,
                        "key": op.key,
                        "valid": false,
                        "error": details.plan_error_json(),
                    }));
                }
                // Infrastructure errors must abort, including failed decision recording.
                Err(DoorError::Other(Error::Backend(error)))
                    if !matches!(
                        error,
                        bilibi_database::Error::Forbidden
                            | bilibi_database::Error::Conflict
                            | bilibi_database::Error::Stale { .. }
                            | bilibi_database::Error::Invalid
                            | bilibi_database::Error::NotFound
                            | bilibi_database::Error::Refused(_)
                    ) =>
                {
                    return Err(Error::Backend(error))
                }
                Err(DoorError::Other(Error::TenantOff)) => return Err(Error::TenantOff),
                Err(DoorError::Other(Error::Backend(bilibi_database::Error::Refused(why))))
                    if why == "ai_tenant_off" =>
                {
                    return Err(Error::TenantOff)
                }
                Err(DoorError::Other(error)) => {
                    valid = false;
                    let reason = match &error {
                        Error::InvalidInput(fields) => {
                            json!({"code":"invalid_input","fields":fields})
                        }
                        Error::Backend(error) if error.is_conflict() => {
                            let mut body = json!({"code":"rejected","reason":"record_changed"});
                            if let Some(current_revision) = error.current_revision() {
                                body["current_revision"] = current_revision.clone();
                            }
                            body
                        }
                        Error::Backend(bilibi_database::Error::Forbidden) | Error::Forbidden => {
                            json!({"code":"missing_capability"})
                        }
                        Error::Backend(bilibi_database::Error::Refused(why)) => {
                            json!({"code":"rejected","reason":why})
                        }
                        Error::Backend(_) => json!({"code":"rejected"}),
                        _ => json!({"code":error.to_string()}),
                    };
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                }
            }
        }
        let results = json!(results);
        Ok((results, valid, reservations))
    }
    pub(crate) async fn preview_one(
        &self,
        tx: &mut PreviewTransaction<'_, '_>,
        scope: &Scope,
        op: &PlannedOperation,
        references: &crate::PlanReferences,
        reservations: &crate::PreviewReservations<'_>,
        prepared: Option<&Value>,
    ) -> Result<Value> {
        self.preview_one_detailed(tx, scope, op, references, reservations, prepared)
            .await
            .map_err(DoorError::into_error)
    }
    async fn preview_one_detailed(
        &self,
        tx: &mut PreviewTransaction<'_, '_>,
        scope: &Scope,
        op: &PlannedOperation,
        references: &crate::PlanReferences,
        reservations: &crate::PreviewReservations<'_>,
        prepared: Option<&Value>,
    ) -> std::result::Result<Value, DoorError> {
        let registered = self
            .registry
            .operations
            .get(op.key.as_str())
            .ok_or(Error::UnknownOperation)?;
        if !registered.definition.channels.allows(scope.channel()) {
            return Err(Error::ChannelNotAllowed.into());
        }
        if references.is_empty() {
            crate::schema::validate(&registered.input, &op.input).map_err(Error::InvalidInput)?;
        } else {
            if let Handler::SafeWrite(owner) = registered.definition.handler {
                crate::plan_references::supported(owner, &op.key, references, "")?;
            }
            crate::schema::validate_plan(
                &registered.input,
                &op.input,
                &references.paths().cloned().collect(),
            )
            .map_err(Error::InvalidInput)?;
        }
        crate::authorize_target_detailed(
            tx.sql(),
            scope,
            registered.definition.capability,
            &op.input,
        )
        .await?;
        let preview = match registered.definition.handler {
            Handler::SafeWrite(owner) if references.is_empty() && owner.simulates_preview() => {
                async {
                    owner
                        .preflight_preview(
                            &crate::TransactionRead(tx.sql(), reservations),
                            scope,
                            &op.input,
                        )
                        .await?;
                    let preview = match tx {
                        PreviewTransaction::Plain(tx) => {
                            self.boundary
                                .simulate(
                                    tx,
                                    scope.mutation_context(op.key.clone()),
                                    async |child| {
                                        owner.simulate_preview(child, scope, &op.input).await
                                    },
                                )
                                .await?
                        }
                        PreviewTransaction::Mutation(tx) => {
                            tx.simulate(async |child| {
                                owner.simulate_preview(child, scope, &op.input).await
                            })
                            .await?
                        }
                    }?;
                    Ok(preview.envelope(&op.key))
                }
                .await
            }
            Handler::SafeWrite(owner)
                if references.is_empty() && matches!(tx, PreviewTransaction::Mutation(_)) =>
            {
                owner
                    .preview_for_commit(
                        &crate::TransactionRead(tx.sql(), reservations),
                        scope,
                        &op.input,
                        prepared,
                    )
                    .await
                    .map(|output| output.envelope(&op.key))
            }
            Handler::SafeWrite(owner) if references.is_empty() => owner
                .preview_prepared(
                    &crate::TransactionRead(tx.sql(), reservations),
                    scope,
                    &op.input,
                    prepared,
                )
                .await
                .map(|output| output.envelope(&op.key)),
            Handler::SafeWrite(owner) => owner
                .preview_dependent(
                    &crate::TransactionRead(tx.sql(), reservations),
                    scope,
                    &op.input,
                    references,
                )
                .await
                .map(|output| {
                    let preview = output.envelope(&op.key);
                    json!({"result":{"owner_preview":preview["result"],"references":references,"notice":"New record IDs and owner eligibility are checked when these steps save together."},"meta":preview["meta"]})
                }),
            _ => Err(Error::WritesNotEnabled),
        };
        preview.map_err(|error| match error {
            source @ (Error::Forbidden | Error::Backend(bilibi_database::Error::Forbidden)) => {
                DoorError::missing(
                    MissingCapability::for_owner_refusal(
                        registered.definition.key,
                        registered.definition.capability,
                        Some(&op.input),
                        scope,
                    ),
                    source,
                )
            }
            other => DoorError::Other(other),
        })
    }
    /// Check writes without changing business records. The caller shows this
    /// review and obtains consent before invoking commit; this service cannot
    /// attest that consent.
    pub async fn preview(
        &self,
        db: &mut Db,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
    ) -> Result<Value> {
        let mut operations = operations.to_vec();
        self.bind_defaults(&mut operations);
        let operations = operations.as_slice();
        let prepared = self
            .prepare_previews(db, None, authority, operations, None)
            .await?;
        self.on_connection(db, async |client| {
            self.preview_on(client, authority, operations, &prepared)
                .await
        })
        .await
    }
    pub(crate) fn bind_defaults(&self, operations: &mut [PlannedOperation]) {
        for op in operations {
            if let Some(Handler::SafeWrite(owner)) = self
                .registry
                .operations
                .get(op.key.as_str())
                .map(|registered| &registered.definition.handler)
            {
                owner.bind_defaults(&mut op.input);
            }
        }
    }
    async fn on_connection_door<T>(
        &self,
        db: &mut Db,
        work: impl AsyncFnOnce(&mut tokio_postgres::Client) -> std::result::Result<T, DoorError>,
    ) -> std::result::Result<T, DoorError> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let result = work(client).await;
        if matches!(
            result,
            Err(DoorError::Other(Error::Backend(
                bilibi_database::Error::UnrecoveredTransaction(_)
            )))
        ) {
            db.discard();
        }
        result
    }
    async fn on_connection<T>(
        &self,
        db: &mut Db,
        work: impl AsyncFnOnce(&mut tokio_postgres::Client) -> Result<T>,
    ) -> Result<T> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let result = work(client).await;
        if matches!(
            result,
            Err(Error::Backend(
                bilibi_database::Error::UnrecoveredTransaction(_)
            ))
        ) {
            db.discard();
        }
        result
    }
    async fn preview_on(
        &self,
        client: &mut tokio_postgres::Client,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        prepared: &[Option<Value>],
    ) -> Result<Value> {
        let mut tx = client
            .transaction()
            .await
            .map_err(bilibi_database::Error::from)?;
        let identity = self
            .workplace_proof(&tx, async {
                authority.verify(&tx).await.map_err(Error::from)
            })
            .await?;
        self.shape(&tx, operations).await?;
        let plan_scope = self
            .workplace_proof(
                &tx,
                self.plan_scope(&tx, &identity.scope, &identity.scope, operations),
            )
            .await?;
        let (results, valid, _) = self
            .previews(
                PreviewTransaction::Plain(&mut tx),
                &plan_scope,
                operations,
                prepared,
            )
            .await?;
        let instance = Instance::resolve(&self.settings, &tx).await?;
        let mut shown_operations = json!(operations);
        if let Some(items) = shown_operations.as_array_mut() {
            for operation in items.iter_mut() {
                match operation["key"]
                    .as_str()
                    .and_then(|key| self.registry.operations.get(key))
                {
                    Some(registered) => {
                        crate::schema::scrub_input(&registered.input, &mut operation["input"]);
                        if let Handler::SafeWrite(owner) = registered.definition.handler {
                            owner.scrub_input(&mut operation["input"]);
                        }
                    }
                    None => {
                        operation["input"] = json!({});
                    }
                }
            }
        }
        let work_company_id = crate::plan_work_company::resolve_work_company_id(
            &self.registry,
            &self.parties,
            &tx,
            &plan_scope,
            operations,
            valid,
        )
        .await?;
        let mut response = json!({"valid":valid,"work_company_id":work_company_id,"operations":shown_operations,"results":results,"meta":{"content_notice":CONTENT_NOTICE}});
        if let Some(agent) = plan_scope.agent() {
            response["permission"] = json!(agent.permission().code());
            response["permission_label"] = json!(agent.permission().label());
            response["permission_cap"] = json!(agent.permission_cap().code());
            response["permission_cap_label"] = json!(agent.permission_cap().label());
            response["settings_url"] = json!(crate::settings_url(&instance));
        }
        tx.commit().await.map_err(bilibi_database::Error::from)?;
        Ok(response)
    }
    /// Recheck and write the supplied operations in one transaction. Authority,
    /// schemas, capabilities and owner previews are all fresh for this write.
    pub async fn commit(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
    ) -> Result<Value> {
        self.commit_with_review(db, scope, authority, operations, CommitReview::Standard)
            .await
    }
    /// Recheck and write with an explicit review standing (`ReviewedCard` for
    /// a live review card, `WithoutReview` for an agent committing directly
    /// under an AI Connect permission that skips review).
    pub async fn commit_with_review(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: CommitReview,
    ) -> Result<Value> {
        self.commit_with_review_for_door(db, scope, authority, operations, review)
            .await
            .map_err(DoorError::into_error)
    }
    /// Like [`Plans::commit_with_review`], carrying structured
    /// [`MissingCapability`] context for agent doors (`/mcp` and `/api/v1`).
    pub async fn commit_with_review_for_door(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: CommitReview,
    ) -> std::result::Result<Value, DoorError> {
        self.commit_inner(db, scope, authority, operations, review, None)
            .await
    }
    pub(crate) async fn commit_reviewed_for_door(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review_commit: crate::review_batches::ReviewCommit<'_>,
    ) -> std::result::Result<Value, DoorError> {
        self.commit_inner(
            db,
            scope,
            authority,
            operations,
            CommitReview::Standard,
            Some(review_commit),
        )
        .await
    }
    async fn commit_inner(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: CommitReview,
        review_commit: Option<crate::review_batches::ReviewCommit<'_>>,
    ) -> std::result::Result<Value, DoorError> {
        if review == CommitReview::WithoutReview && scope.agent().is_none() {
            let instance = self.instance(db).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            }
            .into());
        }
        let preview_prepared = self
            .prepare_previews(db, Some(scope), authority, operations, Some(review))
            .await?;
        let prepared = self
            .prepared(
                db,
                scope,
                authority,
                operations,
                review,
                review_commit.as_ref(),
                &preview_prepared,
            )
            .await?;
        self.on_connection_door(db, async |client| {
            self.commit_on(
                client,
                scope,
                authority,
                operations,
                (&preview_prepared, &prepared),
                review,
                review_commit.as_ref(),
            )
            .await
        })
        .await
    }
    async fn commit_on(
        &self,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        prepared: (&[Option<Value>], &[Option<Value>]),
        review: CommitReview,
        review_commit: Option<&crate::review_batches::ReviewCommit<'_>>,
    ) -> std::result::Result<Value, DoorError> {
        let (preview_prepared, prepared) = prepared;
        let tx = client
            .transaction()
            .await
            .map_err(bilibi_database::Error::from)?;
        let (identity, binding) = self
            .verify_plan_identity(&tx, scope, authority, false)
            .await?;
        self.shape(&tx, operations).await?;
        let work_scope = self
            .workplace_proof(
                &tx,
                self.plan_scope(&tx, scope, &identity.scope, operations),
            )
            .await?;
        let claimed = match review_commit {
            Some(claim) => Some(
                crate::review_batches::verify_and_claim(
                    &tx,
                    &self.registry,
                    &work_scope,
                    operations,
                    claim,
                    true,
                )
                .await?,
            ),
            None => None,
        };
        let review = claimed.as_ref().map_or(review, |c| c.review);
        let live_auto_save = work_scope
            .agent()
            .is_some_and(|agent| agent.permission().skips_review());
        let save_without_review = match review {
            CommitReview::ReviewedCard => false,
            CommitReview::WithoutReview | CommitReview::Standard => live_auto_save,
        };
        if review == CommitReview::WithoutReview && !live_auto_save {
            let instance = Instance::resolve(&self.settings, &tx).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            }
            .into());
        }
        let work_scope = if save_without_review {
            work_scope.saving_without_review()
        } else {
            work_scope
        };
        let context = self.transaction_context(&work_scope, operations, "base.agent_api.write")?;
        let mut tx = self.boundary.adopt(tx, context)?;
        let (results, valid, reservations) = self
            .previews(
                PreviewTransaction::Mutation(&mut tx),
                &work_scope,
                operations,
                preview_prepared,
            )
            .await?;
        if !valid {
            return Err(Error::PlanRejected(results).into());
        }
        let mut owners = std::collections::BTreeSet::new();
        for op in operations {
            if let Some(Handler::SafeWrite(owner)) = self
                .registry
                .operations
                .get(op.key.as_str())
                .map(|registered| &registered.definition.handler)
            {
                owners.insert(owner.owner());
                owner
                    .lock_before_plan(tx.sql(), &work_scope, &op.input)
                    .await?;
            }
        }
        self.lock_plan_credentials(
            tx.sql(),
            scope,
            authority,
            &reservations,
            &identity,
            &binding,
        )
        .await?;
        if let Some(owner) = owners
            .first()
            .filter(|_| operations.len() > 1 && owners.len() == 1)
        {
            reservations.lock_rows(tx.sql(), &work_scope, owner).await?;
        }
        let mut committed = Vec::new();
        let mut audit_events = Vec::new();
        for (index, op) in operations.iter().enumerate() {
            let registered = self
                .registry
                .operations
                .get(op.key.as_str())
                .ok_or(Error::UnknownOperation)?;
            let Handler::SafeWrite(owner) = registered.definition.handler else {
                return Err(Error::WritesNotEnabled.into());
            };
            let input = crate::plan_references::resolve(&registered.input, &op.input, &committed)?;
            crate::schema::validate(&registered.input, &input).map_err(Error::InvalidInput)?;
            let staged = prepared[index]
                .as_ref()
                .or(preview_prepared[index].as_ref());
            let result = owner
                .commit_prepared(&mut tx, &work_scope, &input, staged)
                .await
                .map_err(|error| match error {
                    source @ (Error::Forbidden
                    | Error::Backend(bilibi_database::Error::Forbidden)) => DoorError::missing(
                        MissingCapability::for_owner_refusal(
                            registered.definition.key,
                            registered.definition.capability,
                            Some(&input),
                            &work_scope,
                        ),
                        source,
                    ),
                    other => DoorError::Other(other),
                })?;
            if let Some(event) = owner.audit_event(&op.key) {
                audit_events.push(event);
            }
            committed.push(json!({"index":index,"key":op.key,"created":owner.creates(),"result":result.envelope(&op.key)}));
        }
        // Reprove the credential and workplace after owner execution, including
        // eligibility changes made by operations in this write.
        let final_identity = self
            .workplace_proof(tx.sql(), async {
                authority.verify(tx.sql()).await.map_err(Error::from)
            })
            .await?;
        let final_scope = if let Some(company) = work_scope.current_company() {
            self.workplace_proof(tx.sql(), async {
                self.authentication
                    .reprove_work_company(tx.sql(), &final_identity.scope, company)
                    .await
                    .map_err(Error::from)
            })
            .await?
        } else {
            final_identity.scope.clone()
        };
        let reducing_permission = operations.len() == 1
            && operations.iter().any(|op| {
                self.registry
                    .operations
                    .get(op.key.as_str())
                    .is_some_and(|registered| match registered.definition.handler {
                        Handler::SafeWrite(owner) => owner.reduces_agent_permission(),
                        _ => false,
                    })
            });
        let instance = Instance::resolve(&self.settings, tx.sql()).await?;
        if save_without_review
            && !reducing_permission
            && !final_scope
                .agent()
                .is_some_and(|agent| agent.permission().skips_review())
        {
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            }
            .into());
        }
        if !reducing_permission
            && (scope.agent().map(|agent| agent.permission())
                != final_identity.scope.agent().map(|agent| agent.permission())
                || work_scope.agent().map(|agent| agent.permission())
                    != final_scope.agent().map(|agent| agent.permission()))
        {
            return Err(bilibi_database::Error::Conflict.into());
        }
        if binding
            != self::binding(&PlanIdentity {
                scope: final_scope,
                credential_binding: final_identity.credential_binding,
            })?
        {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        if let (Some(claim), Some(claimed)) = (review_commit, claimed.as_ref()) {
            crate::review_batches::record_batch(
                tx.sql(),
                &self.registry,
                claim.id,
                operations,
                &committed,
                &claimed.row_indices,
            )
            .await?;
        }
        if audit_events.is_empty() {
            tx.commit().await?;
        } else {
            if audit_events.len() < operations.len() {
                audit_events.push("base.agent_api.write");
            }
            tx.commit_operations(&audit_events).await?;
        }
        let mut answer = json!({"results":committed,"meta":{"content_notice":CONTENT_NOTICE}});
        if save_without_review {
            if let Some(permission) = work_scope.agent().map(|agent| agent.permission()) {
                answer["agent_permission"] = json!(permission.code());
                answer["permission_label"] = json!(permission.label());
            }
        }
        Ok(answer)
    }
    /// One write reviewed and committed in a single transaction, for a caller
    /// whose person has just reviewed the input (a page's form). The owner's
    /// preview runs first and its refusal comes back typed, then the same
    /// checks as `commit` and the owner's commit. No code is issued: the
    /// review and the write share the transaction, and the owner's version
    /// fence recognises a repeat.
    pub async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        op: &PlannedOperation,
    ) -> Result<Value> {
        let preview_prepared = self.prepare_preview_one(db, scope, authority, op).await?;
        let prepared = self
            .prepared_one(db, scope, authority, op, preview_prepared.as_ref())
            .await?;
        self.on_connection(db, async |client| {
            self.submit_on(
                client,
                scope,
                authority,
                op,
                (preview_prepared.as_ref(), prepared.as_ref()),
            )
            .await
        })
        .await
    }
    async fn submit_on(
        &self,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        op: &PlannedOperation,
        prepared: (Option<&Value>, Option<&Value>),
    ) -> Result<Value> {
        let (preview_prepared, prepared) = prepared;
        let registered = self
            .registry
            .operations
            .get(op.key.as_str())
            .ok_or(Error::UnknownOperation)?;
        let Handler::SafeWrite(owner) = registered.definition.handler else {
            return Err(Error::WritesNotEnabled);
        };
        let context = self.transaction_context(
            scope,
            std::slice::from_ref(op),
            owner.audit_event(&op.key).unwrap_or(&op.key),
        )?;
        let mut tx = self.boundary.begin(client, context).await?;
        let (identity, binding) = self
            .verify_plan_identity(tx.sql(), scope, authority, false)
            .await?;
        self.shape(tx.sql(), std::slice::from_ref(op)).await?;
        let reservations = crate::PreviewReservations::default();
        self.preview_one(
            &mut PreviewTransaction::Mutation(&mut tx),
            scope,
            op,
            &crate::PlanReferences::default(),
            &reservations,
            preview_prepared,
        )
        .await?;
        self.lock_plan_credentials(
            tx.sql(),
            scope,
            authority,
            &reservations,
            &identity,
            &binding,
        )
        .await?;
        let result = owner
            .commit_prepared(&mut tx, scope, &op.input, prepared.or(preview_prepared))
            .await?;
        let final_identity = self
            .workplace_proof(tx.sql(), async {
                authority.verify(tx.sql()).await.map_err(Error::from)
            })
            .await?;
        if binding != self::binding(&final_identity)? {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        tx.commit().await?;
        Ok(result.envelope(&op.key))
    }
}
impl Plans {
    /// The authority proves the caller's own account, as commit checks it.
    pub(crate) async fn verified(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        authority: &dyn PlanAuthority,
    ) -> Result<PlanIdentity> {
        let identity = self
            .workplace_proof(tx, async {
                authority.verify(tx).await.map_err(Error::from)
            })
            .await?;
        if scope_binding(scope) != scope_binding(&identity.scope) {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        binding(&identity)?;
        Ok(identity)
    }
}
fn scope_binding(scope: &Scope) -> Value {
    let company = match scope.channel() {
        Channel::Web => scope.current_company(),
        Channel::Api | Channel::Mcp | Channel::Job => None,
    };
    json!([
        scope.tenant(),
        "user",
        scope.user(),
        scope.actor().person(),
        company,
        scope.actor().organisation(),
        scope.actor().affiliation()
    ])
}
fn binding(identity: &PlanIdentity) -> Result<String> {
    if identity.credential_binding.is_empty() || identity.credential_binding.len() > 1024 {
        return Err(bilibi_database::Error::Unauthorized.into());
    }
    Ok(json!([
        "bilibi-agent-identity-v1",
        scope_binding(&identity.scope),
        identity.credential_binding
    ])
    .to_string())
}

use bilibi_module_registry::{Contribution, Provenance};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, ValueType};
// Operator-editable in the Settings editor; the MCP limit sits
// beside them in `mcp.rs`.
macro_rules! plan_setting {
    ($key:literal,$default:literal,$min:literal,$max:literal,$label:literal,$help:literal) => {
        inventory::submit! { Contribution::new(bilibi_settings::DEFINITIONS,$key,Provenance {module:"base/agent_api",source:file!(),line:line!()}, &Setting::Definition(Definition {
            value_type:ValueType::Integer,scopes:&[ScopeKind::Global],default:||json!($default),nullable:false,encrypted:false,minimum:Some($min),maximum:Some($max),validator:None,
            editor:Some(Editor { group:"Agent API", label:$label, help:$help, capability:None, reveal_duration_ms: 5_000 }),
        })) }
    };
}
plan_setting!(
    "agent_api.plan_max_operations",
    20,
    1.0,
    100.0,
    "Operations per agent plan",
    "Most changes an agent can propose in one plan."
);

// Explicitly sort at every depth, even if another crate enables preserve_order.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        scalar => scalar.clone(),
    }
}
