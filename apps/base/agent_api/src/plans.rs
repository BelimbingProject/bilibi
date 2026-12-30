//! Dry-run reviews and writes, with same-request record references.
//! Owners validate/lock reference facts and write through the outer audit transaction.
use crate::plan_work_company::{Workplace, WorkplaceSource};
use crate::receipt::Receipt;
use crate::review_batches::ReviewRows;
use crate::review_binding::{Bindings, Pass};
use crate::{
    input::step_scope, plan_prepare::PreviewFacts, DoorError, Error, Handler, MissingCapability,
    Registry, Result, CONTENT_NOTICE,
};
use bilibi_database::{Context, Db, MutationBoundary};
use bilibi_party_ids::{OrganisationId, PersonId};
pub use bilibi_session::CredentialHold;
use bilibi_session::Sessions;
use bilibi_settings::Settings;
use bilibi_system_instance::Instance;
use bilibi_tenancy::{Authentication, Channel, PartyProofs, ProofFuture, ReadClient, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{borrow::Cow, future::Future, sync::Arc};
use tokio_postgres::Transaction;

pub(crate) const WORKPLACE_PROOF_BOUNDS: &str = "SET LOCAL lock_timeout = '150ms'";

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
    /// can skip review, or every step needs no approval, and no review card
    /// owns this commit, the audit facet records the connection's permission
    /// level.
    #[default]
    Standard,
    /// Committed from an active review card (`review_entries` or browser
    /// review page). Always recorded as reviewed (no saved-permission facet).
    ReviewedCard,
    /// Explicitly commits without a review card. Hard-refused with
    /// `Error::ReviewRequired` unless the connection's live permission skips
    /// review on initial and final proof, or every step needs no approval.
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
    /// Map a saved destination to a record for a fresh read. This grants no access.
    fn record_on_path(&self, _path: &str) -> Option<(&'static str, String)> {
        None
    }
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
    fn record_on_path(&self, path: &str) -> Option<(&'static str, String)> {
        self.inner.record_on_path(path)
    }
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

pub(crate) use crate::plan_preview::PreviewTransaction;

pub struct Plans {
    pub(crate) boundary: Arc<MutationBoundary>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) settings: Arc<Settings>,
    authentication: Arc<Authentication>,
    pub(crate) parties: Arc<PartyProofs>,
    sessions: Arc<Sessions>,
}

pub(crate) struct ReviewSettings {
    pub max_operations: u64,
    pub requests_per_minute: u64,
}

struct CommitRequest<'a> {
    key: Option<&'a str>,
    scope: &'a Scope,
    authority: &'a dyn PlanAuthority,
    operations: &'a [PlannedOperation],
    review: CommitReview,
    review_commit: Option<&'a crate::review_batches::ReviewCommit<'a>>,
}

enum Open<'a> {
    Write(Box<CommitSession<'a>>),
    Replay(crate::receipt::Saved),
}

enum CompletedCommit {
    Write(Value),
    Replay(crate::receipt::Saved),
}

struct CommitSession<'a> {
    receipt: Option<Receipt>,
    tx: bilibi_database::MutationTransaction<'a>,
    identity: PlanIdentity,
    binding: String,
    work_scope: Scope,
    claimed: Option<crate::review_batches::ClaimedBatch>,
    save_without_review: bool,
}
/// Drops a connection whose transaction could not be recovered, so the unit
/// takes a fresh one.
fn discard_unrecovered<T>(db: &mut Db, result: &Result<T>) {
    if matches!(
        result,
        Err(Error::Backend(
            bilibi_database::Error::UnrecoveredTransaction(_)
        ))
    ) {
        db.discard();
    }
}

enum PreviewReceipt<'a> {
    None,
    Issue,
    Recheck(&'a Bindings),
    Batch {
        selection: ReviewRows<'a>,
        submitted: &'a [PlannedOperation],
    },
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
    pub(crate) async fn verify_plan_identity(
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
                    bilibi_tenancy::without_row_locks(tx, async {
                        authority.verify_unheld(tx).await.map_err(Error::from)
                    })
                    .await
                }
            })
            .await?;
        let binding = matching_binding(scope, &identity)?;
        Ok((identity, binding))
    }
    pub(crate) async fn lock_plan_credentials(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        reservations: &crate::PreviewReservations<'_>,
        initial_identity: &PlanIdentity,
        initial_binding: &str,
    ) -> Result<()> {
        bilibi_tenancy::resume_row_locks(tx).await?;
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
    pub(crate) fn transaction_context(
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
        source: WorkplaceSource<'_>,
    ) -> Result<Scope> {
        // A tenant-setup scope has no workplace in the tenant it sets up: the
        // setup capabilities are tenant-wide (ADR 36).
        if scope.agent().is_none() || scope.setup_operator().is_some() {
            return Ok(scope.clone());
        }
        let Some(company) = source
            .resolve(tx, &self.registry, scope, credential_scope, operations)
            .await?
        else {
            return Ok(scope.clone());
        };
        self.authentication
            .reprove_work_company(tx, scope, company)
            .await
            .map_err(|err| match err {
                bilibi_database::Error::Forbidden
                    if !matches!(source, WorkplaceSource::Current) =>
                {
                    crate::plan_work_company::replan()
                }
                other => Error::from(other),
            })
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
    /// Why this plan needs no approval: every step's owner declares it.
    pub(crate) fn without_approval(&self, operations: &[PlannedOperation]) -> Option<&'static str> {
        let mut reasons = operations.iter().map(|op| {
            self.registry
                .operations
                .get(op.key.as_str())?
                .definition
                .without_approval()
        });
        let first = reasons.next()??;
        reasons.all(|reason| reason.is_some()).then_some(first)
    }
    /// Whether an AI connection may commit this plan with no review.
    pub(crate) fn may_skip_review(&self, scope: &Scope, operations: &[PlannedOperation]) -> bool {
        scope.agent().is_some_and(|agent| {
            agent.permission().skips_review() || self.without_approval(operations).is_some()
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
        scope: &Scope,
        operations: &[PlannedOperation],
    ) -> Result<String> {
        let max = max_operations(&self.settings, tx).await?;
        if operations.is_empty()
            || operations
                .iter()
                .any(|op| op.key.len() > 255 || !op.input.is_object())
        {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec!["must be a bounded non-empty list of key/input objects".into()],
            )])));
        }
        if operations.len() as u64 > max {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec![format!(
                    "This Bilibi accepts at most {max} operations in one plan. Split the batch and send the rest in another plan."
                )],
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
        if scope.agent().is_some() {
            for op in operations {
                if let Some(Handler::SafeWrite(owner)) = self
                    .registry
                    .operations
                    .get(op.key.as_str())
                    .map(|registered| &registered.definition.handler)
                {
                    crate::review_binding::reject_supplied(*owner, &op.input)?;
                }
            }
        }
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
    /// Check writes without changing business records. The caller shows this
    /// review and obtains consent before invoking commit; this service cannot
    /// attest that consent.
    pub async fn preview(
        &self,
        db: &mut Db,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
    ) -> Result<Value> {
        self.preview_inner(
            db,
            authority,
            operations,
            PreviewReceipt::None,
            WorkplaceSource::Current,
        )
        .await
    }

    /// Agent transports give the caller a key to echo with this exact write.
    pub async fn preview_for_door(
        &self,
        db: &mut Db,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
    ) -> Result<Value> {
        self.preview_inner(
            db,
            authority,
            operations,
            PreviewReceipt::Issue,
            WorkplaceSource::Current,
        )
        .await
    }

    pub(crate) async fn preview_card(
        &self,
        db: &mut Db,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        id: &str,
        rows: Option<&[usize]>,
        trusted_card: bool,
    ) -> Result<Value> {
        // Commit keys cover the submitted operations before the owner's own
        // defaults, which depend on when they are read.
        let operations = &*self.with_schema_defaults(operations);
        if rows.is_some_and(|rows| rows.len() != operations.len()) {
            return Err(Error::Forbidden);
        }
        let receipt = PreviewReceipt::Batch {
            selection: ReviewRows {
                id,
                rows,
                trusted_card,
            },
            submitted: operations,
        };
        self.preview_inner(
            db,
            authority,
            operations,
            receipt,
            WorkplaceSource::Card(id),
        )
        .await
    }

    async fn preview_inner(
        &self,
        db: &mut Db,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        receipt: PreviewReceipt<'_>,
        mut source: WorkplaceSource<'_>,
    ) -> Result<Value> {
        let mut operations = operations.to_vec();
        self.bind_defaults(&mut operations);
        let operations = operations.as_slice();
        // Only cards with owner facts to retain write a pending receipt.
        let saves_batch = matches!(receipt, PreviewReceipt::Batch { .. }) && operations.iter().any(|op| {
            self.registry.operations.get(op.key.as_str()).is_some_and(|registered|
                matches!(registered.definition.handler, Handler::SafeWrite(owner) if owner.review_binding().is_some()))
        });
        if saves_batch
            && matches!(
                receipt,
                PreviewReceipt::Batch {
                    selection: ReviewRows { rows: None, .. },
                    ..
                }
            )
        {
            return Err(crate::invalid(
                "review_rows",
                "Send the positions of the rows to check.",
            ));
        }
        let prepared = self
            .prepare_previews(db, None, authority, operations, None, &mut source)
            .await?;
        let client = if matches!(receipt, PreviewReceipt::Issue) || saves_batch {
            db.get_mut().await
        } else {
            db.get_mut_to_read().await
        }
        .map_err(bilibi_database::Error::from)?;
        let result = self
            .preview_on(client, authority, operations, &prepared, receipt, source)
            .await;
        discard_unrecovered(db, &result);
        result
    }
    pub(crate) fn bind_defaults(&self, operations: &mut [PlannedOperation]) {
        for op in operations {
            let Some(registered) = self.registry.operations.get(op.key.as_str()) else {
                continue;
            };
            crate::schema::fill_defaults(&registered.input, &mut op.input);
            if let Handler::SafeWrite(owner) = registered.definition.handler {
                owner.bind_defaults(&mut op.input);
            }
        }
    }
    /// `operations` with every left-out required field that declares a default
    /// filled in, as the plan filled it, so a commit of the caller's own words
    /// is the write that was planned.
    fn with_schema_defaults<'a>(
        &self,
        operations: &'a [PlannedOperation],
    ) -> Cow<'a, [PlannedOperation]> {
        let schema = |op: &PlannedOperation| {
            let registered = self.registry.operations.get(op.key.as_str())?;
            crate::schema::lacks_default(&registered.input, &op.input).then_some(&registered.input)
        };
        if operations.iter().all(|op| schema(op).is_none()) {
            return Cow::Borrowed(operations);
        }
        let mut filled = operations.to_vec();
        for op in &mut filled {
            if let Some(schema) = schema(op) {
                crate::schema::fill_defaults(schema, &mut op.input);
            }
        }
        Cow::Owned(filled)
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
    pub(crate) async fn on_connection<T>(
        &self,
        db: &mut Db,
        work: impl AsyncFnOnce(&mut tokio_postgres::Client) -> Result<T>,
    ) -> Result<T> {
        let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
        let result = work(client).await;
        discard_unrecovered(db, &result);
        result
    }
    async fn preview_on(
        &self,
        client: &mut tokio_postgres::Client,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        prepared: &[PreviewFacts],
        receipt: PreviewReceipt<'_>,
        source: WorkplaceSource<'_>,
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
        let encoded = self.shape(&tx, &identity.scope, operations).await?;
        let plan_scope = self
            .workplace_proof(
                &tx,
                self.plan_scope(&tx, &identity.scope, &identity.scope, operations, source),
            )
            .await?;
        let mut captured = Bindings::new();
        let mut bindings = match receipt {
            PreviewReceipt::Issue | PreviewReceipt::Batch { .. } => Pass::Capture(&mut captured),
            PreviewReceipt::Recheck(reviewed) => Pass::Verify(reviewed),
            PreviewReceipt::None => Pass::Unbound,
        };
        let (results, valid, _) = self
            .previews(
                PreviewTransaction::Plain(&mut tx),
                &plan_scope,
                operations,
                prepared,
                &mut bindings,
            )
            .await?;
        if !valid {
            captured.clear();
        }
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
        match receipt {
            PreviewReceipt::Issue => {
                response["request_key"] =
                    json!(Receipt::issue(&tx, &identity, &encoded, &plan_scope, &captured).await?)
            }
            PreviewReceipt::Batch {
                selection:
                    selection @ ReviewRows {
                        rows: Some(rows), ..
                    },
                submitted,
            } if valid => {
                if !captured.is_empty() {
                    self.workplace_proof(
                        &tx,
                        crate::review_batches::verify_and_claim(
                            &tx,
                            &self.registry,
                            &plan_scope,
                            submitted,
                            &selection,
                            true,
                        ),
                    )
                    .await?;
                }
                let encoded = canonical(&json!(submitted)).to_string();
                response["submission"] = crate::receipt::submission(
                    &tx,
                    &identity,
                    &plan_scope,
                    selection.id,
                    rows,
                    selection.trusted_card,
                    &encoded,
                    &captured,
                )
                .await?;
            }
            _ => {}
        }
        if let Some(agent) = plan_scope.agent() {
            response["may_skip_review"] =
                json!(valid && self.may_skip_review(&plan_scope, operations));
            response["permission"] = json!(agent.permission().code());
            response["permission_label"] = json!(agent.permission().label());
            response["permission_cap"] = json!(agent.permission_cap().code());
            response["permission_cap_label"] = json!(agent.permission_cap().label());
            response["settings_url"] = json!(crate::settings_url(&instance));
            if let Some(why) = self.without_approval(operations) {
                response["without_approval"] = json!(why);
            }
            crate::plan_review::attach_digest(&plan_scope, &instance.origin, &mut response);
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
        self.commit_inner(
            db,
            CommitRequest {
                scope,
                authority,
                operations,
                review,
                key: None,
                review_commit: None,
            },
        )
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
        request_key: &str,
    ) -> std::result::Result<Value, DoorError> {
        // Older clients omit the key. Refuse before preparing any owner inputs.
        if request_key.trim().is_empty() {
            return Err(crate::invalid(
                "request_key",
                "Update your client to send the original plan's request_key with every commit and retry.",
            )
            .into());
        }
        self.commit_inner(
            db,
            CommitRequest {
                scope,
                authority,
                operations,
                review,
                key: Some(request_key),
                review_commit: None,
            },
        )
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
            CommitRequest {
                scope,
                authority,
                operations,
                review: CommitReview::Standard,
                key: None,
                review_commit: Some(&review_commit),
            },
        )
        .await
    }

    /// A client rechecking a saved plan may have missed the first reply.
    /// Recheck the same write without minting another request key.
    pub async fn recheck(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        key: &str,
    ) -> Result<Value> {
        let operations = &*self.with_schema_defaults(operations);
        let (receipt, answer) = self
            .previous(db, scope, authority, operations, Some(key), None)
            .await?;
        if let Some(answer) = answer {
            return Ok(json!({"committed":answer}));
        }
        let receipt = receipt.ok_or(Error::Forbidden)?;
        let source = WorkplaceSource::Plan(receipt.workplace.ok_or(Error::Forbidden)?);
        let mut plan = self
            .preview_inner(
                db,
                authority,
                operations,
                PreviewReceipt::Recheck(&receipt.reviewed),
                source,
            )
            .await?;
        plan["request_key"] = json!(key);
        Ok(plan)
    }

    async fn previous(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        key: Option<&str>,
        review_commit: Option<&crate::review_batches::ReviewCommit<'_>>,
    ) -> Result<(Option<Receipt>, Option<Value>)> {
        let client = db
            .get_mut_to_read()
            .await
            .map_err(bilibi_database::Error::from)?;
        let tx = client
            .transaction()
            .await
            .map_err(bilibi_database::Error::from)?;
        let identity = self
            .workplace_proof(&tx, async {
                authority.verify(&tx).await.map_err(Error::from)
            })
            .await?;
        let encoded = self.shape(&tx, &identity.scope, operations).await?;
        let (receipt, answer) = self
            .receipt(&tx, &identity, scope, &encoded, key, review_commit, false)
            .await?;
        tx.rollback().await.map_err(bilibi_database::Error::from)?;
        let answer = match answer {
            Some(saved) => Some(
                self.replay_answer(client, authority, operations, saved)
                    .await?,
            ),
            None => None,
        };
        Ok((receipt, answer))
    }

    async fn commit_inner(
        &self,
        db: &mut Db,
        request: CommitRequest<'_>,
    ) -> std::result::Result<Value, DoorError> {
        let filled = self.with_schema_defaults(request.operations);
        let request = CommitRequest {
            operations: &filled,
            ..request
        };
        let CommitRequest {
            scope,
            authority,
            operations,
            review,
            review_commit,
            ..
        } = request;
        if review == CommitReview::WithoutReview && scope.agent().is_none() {
            let instance = self.instance(db).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            }
            .into());
        }
        // Most writes can go straight to the lock. Owners that prepare
        // outside it must first check for a completed write or a wrong key.
        let external = (request.key.is_some() || review_commit.is_some())
            && operations.iter().any(|op| {
                self.registry
                    .operations
                    .get(op.key.as_str())
                    .is_some_and(|registered| {
                        matches!(registered.definition.handler, Handler::SafeWrite(owner)
                    if owner.prepares_input(&op.input) || owner.prepares_preview_input(&op.input))
                    })
            });
        let mut source = review_commit.map_or(WorkplaceSource::Current, |review| {
            WorkplaceSource::Card(review.selection.id)
        });
        let mut pending = None;
        if external {
            let (receipt, answer) = self
                .previous(db, scope, authority, operations, request.key, review_commit)
                .await?;
            if let Some(answer) = answer {
                return Ok(answer);
            }
            if review_commit.is_none() {
                if let Some(workplace) = receipt.as_ref().and_then(|r| r.workplace) {
                    source = WorkplaceSource::Plan(workplace);
                }
            }
            pending = receipt;
        }
        let staged = async {
            let preview_prepared = self
                .prepare_previews(
                    db,
                    Some(scope),
                    authority,
                    operations,
                    Some(review),
                    &mut source,
                )
                .await?;
            let prepared = self
                .prepared(
                    db,
                    scope,
                    authority,
                    operations,
                    review,
                    review_commit,
                    &preview_prepared,
                    source,
                    pending.as_ref().map(|r| &r.reviewed),
                )
                .await?;
            Ok::<_, Error>((preview_prepared, prepared))
        }
        .await;
        let (preview_prepared, prepared) = match staged {
            Ok(staged) => staged,
            Err(error) => {
                // Another copy may have finished during preparation.
                if external {
                    if let (_, Some(answer)) = self
                        .previous(db, scope, authority, operations, request.key, review_commit)
                        .await?
                    {
                        return Ok(answer);
                    }
                }
                return Err(error.into());
            }
        };
        self.on_connection_door(db, async |client| {
            match self
                .commit_on(client, &request, (&preview_prepared, &prepared))
                .await?
            {
                CompletedCommit::Write(answer) => Ok(answer),
                CompletedCommit::Replay(saved) => Ok(self
                    .replay_answer(client, authority, operations, saved)
                    .await?),
            }
        })
        .await
    }
    async fn open_commit_session<'a>(
        &self,
        client: &'a mut tokio_postgres::Client,
        request: &CommitRequest<'_>,
    ) -> std::result::Result<Open<'a>, DoorError> {
        let tx = client
            .transaction()
            .await
            .map_err(bilibi_database::Error::from)?;
        // Keep pre-lock identity, workplace, admission, and preview checks
        // unheld until `lock_plan_credentials` locks delegated credentials and
        // sessions in canonical order.
        bilibi_tenancy::suspend_row_locks(&tx).await?;
        let identity = self
            .workplace_proof(&tx, async {
                request
                    .authority
                    .verify_unheld(&tx)
                    .await
                    .map_err(Error::from)
            })
            .await?;
        let encoded = self.shape(&tx, &identity.scope, request.operations).await?;
        let (receipt, answer) = self
            .receipt(
                &tx,
                &identity,
                request.scope,
                &encoded,
                request.key,
                request.review_commit,
                true,
            )
            .await?;
        if let Some(saved) = answer {
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
            return Ok(Open::Replay(saved));
        }
        let binding = matching_binding(request.scope, &identity)?;
        let source = match (
            request.review_commit,
            receipt.as_ref().and_then(|r| r.workplace),
        ) {
            (Some(review), _) => WorkplaceSource::Card(review.selection.id),
            (_, Some(workplace)) => WorkplaceSource::Plan(workplace),
            _ => WorkplaceSource::Current,
        };
        let work_scope = self
            .workplace_proof(
                &tx,
                self.plan_scope(
                    &tx,
                    request.scope,
                    &identity.scope,
                    request.operations,
                    source,
                ),
            )
            .await?;
        if let Some(workplace) = receipt.as_ref().and_then(|r| r.workplace) {
            if workplace.company != work_scope.current_company()
                || workplace.tenant != work_scope.tenant()
            {
                return Err(crate::plan_work_company::replan().into());
            }
        }
        let claimed = match request.review_commit {
            Some(claim) => Some(
                crate::review_batches::verify_and_claim(
                    &tx,
                    &self.registry,
                    &work_scope,
                    request.operations,
                    &claim.selection,
                    false,
                )
                .await?,
            ),
            None => None,
        };
        let review = claimed.as_ref().map_or(request.review, |c| c.review);
        let live_auto_save = work_scope
            .agent()
            .is_some_and(|agent| agent.permission().skips_review());
        let save_without_review = match review {
            CommitReview::ReviewedCard => false,
            CommitReview::WithoutReview | CommitReview::Standard => live_auto_save,
        };
        if review == CommitReview::WithoutReview
            && !self.may_skip_review(&work_scope, request.operations)
        {
            let instance = Instance::resolve(&self.settings, &tx).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            }
            .into());
        }
        let unapproved = save_without_review
            || (review != CommitReview::ReviewedCard
                && self.without_approval(request.operations).is_some());
        let work_scope = if unapproved {
            work_scope.saving_without_review()
        } else {
            work_scope
        };
        let context =
            self.transaction_context(&work_scope, request.operations, "base.agent_api.write")?;
        let tx = self.boundary.adopt(tx, context)?;
        Ok(Open::Write(Box::new(CommitSession {
            receipt,
            tx,
            identity,
            binding,
            work_scope,
            claimed,
            save_without_review,
        })))
    }
    async fn commit_on(
        &self,
        client: &mut tokio_postgres::Client,
        request: &CommitRequest<'_>,
        prepared: (&[PreviewFacts], &[Option<Value>]),
    ) -> std::result::Result<CompletedCommit, DoorError> {
        let (preview_prepared, _) = prepared;
        let operations = request.operations;
        {
            let mut session = match self.open_commit_session(client, request).await? {
                Open::Replay(saved) => return Ok(CompletedCommit::Replay(saved)),
                Open::Write(session) => *session,
            };
            let preview_result = self
                .previews_plain(
                    PreviewTransaction::Mutation(&mut session.tx),
                    &session.work_scope,
                    operations,
                    preview_prepared,
                    &mut session
                        .receipt
                        .as_ref()
                        .map_or(Pass::Unbound, |r| Pass::Verify(&r.reviewed)),
                )
                .await;
            let (results, valid, reservations, can_retry_simulated) = match preview_result {
                Ok(values) => values,
                Err(error) => {
                    session.tx.rollback().await?;
                    return Err(error.into());
                }
            };
            if valid {
                return self
                    .finish_commit_session(session, request, reservations, prepared, false)
                    .await;
            }
            if !can_retry_simulated {
                session.tx.rollback().await?;
                return Err(Error::PlanRejected(results).into());
            }
            // Plain preview failed on a later step that may depend on earlier
            // steps' writes (such as chained status transitions). Roll back,
            // simulate in an isolated rolled-back transaction so PostgreSQL
            // immediately drops its top-level XID and every simulation lock,
            // then reopen the write transaction cleanly.
            let CommitSession { tx, .. } = session;
            tx.rollback().await?;
        }
        let sim_reservations = {
            let mut sim_session = match self.open_commit_session(client, request).await? {
                Open::Replay(saved) => return Ok(CompletedCommit::Replay(saved)),
                Open::Write(session) => *session,
            };
            let sim_result = self
                .previews(
                    PreviewTransaction::Mutation(&mut sim_session.tx),
                    &sim_session.work_scope,
                    operations,
                    preview_prepared,
                    &mut sim_session
                        .receipt
                        .as_ref()
                        .map_or(Pass::Unbound, |r| Pass::Verify(&r.reviewed)),
                )
                .await;
            let CommitSession { tx, .. } = sim_session;
            tx.rollback().await?;
            let (sim_results, sim_valid, sim_reservations) = sim_result?;
            if !sim_valid {
                return Err(Error::PlanRejected(sim_results).into());
            }
            sim_reservations
        };
        let session = match self.open_commit_session(client, request).await? {
            Open::Replay(saved) => return Ok(CompletedCommit::Replay(saved)),
            Open::Write(session) => *session,
        };
        if let Err(error) = self
            .admit_all(session.tx.sql(), &session.work_scope, operations)
            .await
        {
            session.tx.rollback().await?;
            return Err(error.into());
        }
        self.finish_commit_session(session, request, sim_reservations, prepared, true)
            .await
    }
    async fn finish_commit_session(
        &self,
        session: CommitSession<'_>,
        request: &CommitRequest<'_>,
        reservations: crate::PreviewReservations<'_>,
        prepared: (&[PreviewFacts], &[Option<Value>]),
        preview_before_step: bool,
    ) -> std::result::Result<CompletedCommit, DoorError> {
        let (preview_prepared, prepared) = prepared;
        let CommitRequest {
            scope,
            authority,
            operations,
            review_commit,
            ..
        } = *request;
        let CommitSession {
            receipt,
            mut tx,
            identity,
            binding,
            work_scope,
            claimed,
            save_without_review,
        } = session;
        let (committed, links, mut audit_events) = match async {
            let mut owners = std::collections::BTreeSet::new();
            let mut ordered_locks: Vec<(
                &str,
                usize,
                &'static dyn crate::WriteHandler,
                &PlannedOperation,
            )> = Vec::new();
            let mut waiting = vec![None; operations.len()];
            for (index, op) in operations.iter().enumerate() {
                let Some(registered) = self.registry.operations.get(op.key.as_str()) else {
                    continue;
                };
                if let Handler::SafeWrite(owner) = registered.definition.handler {
                    owners.insert(owner.owner());
                    waiting[index] = crate::plan_references::waiting(
                        &self.registry,
                        registered,
                        owner,
                        operations,
                        index,
                    )?;
                    ordered_locks.push((owner.owner(), index, owner, op));
                }
            }
            ordered_locks.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
            for (_, index, owner, op) in ordered_locks {
                crate::plan_references::lock_before_plan(
                    owner,
                    tx.sql(),
                    &step_scope(&work_scope, &op.input),
                    &op.input,
                    waiting[index].as_ref(),
                )
                .await?;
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
            // Revocation locks the connection before ending its reviews.
            // Recheck the exact positions after taking those locks. A concurrent
            // save must never shift an unnumbered batch onto another row.
            if let (Some(claim), Some(before)) = (review_commit, &claimed) {
                let locked = crate::review_batches::verify_and_claim(
                    tx.sql(),
                    &self.registry,
                    &work_scope,
                    operations,
                    &claim.selection,
                    true,
                )
                .await?;
                if locked.row_indices != before.row_indices || locked.review != before.review {
                    return Err(bilibi_database::Error::Conflict.into());
                }
            }
            if let Some(owner) = owners
                .first()
                .filter(|_| operations.len() > 1 && owners.len() == 1)
            {
                reservations.lock_rows(tx.sql(), &work_scope, owner).await?;
            }
            let mut committed = Vec::new();
            let mut review_refs = Vec::new();
            let mut resolved_inputs = Vec::with_capacity(operations.len());
            let mut audit_events = Vec::new();
            let step_reservations = crate::PreviewReservations::default();
            let mut reviewed = receipt
                .as_ref()
                .map_or(Pass::Unbound, |r| Pass::Verify(&r.reviewed));
            for (index, op) in operations.iter().enumerate() {
                let registered = self
                    .registry
                    .operations
                    .get(op.key.as_str())
                    .ok_or(Error::UnknownOperation)?;
                let Handler::SafeWrite(owner) = registered.definition.handler else {
                    return Err(Error::WritesNotEnabled.into());
                };
                let input =
                    crate::plan_references::resolve(&registered.input, &op.input, &committed)?;
                crate::schema::validate(&registered.input, &input).map_err(Error::InvalidInput)?;
                let scope = step_scope(&work_scope, &op.input);
                // The checks before the write saw only the link. Prove the
                // capability on the record it stands for, as the preview did.
                if waiting[index].is_some() {
                    crate::authorize_target_detailed(
                        tx.sql(),
                        &scope,
                        registered.definition.capability,
                        &input,
                    )
                    .await?;
                }
                // After a rolled-back simulation preview, the fresh write
                // transaction has none of the simulation's transaction-local state.
                // Re-run each non-simulated step's preview_for_commit right before
                // commit_prepared so handlers checking a transaction-local review
                // fence see prior steps' writes and their own live review here.
                if preview_before_step && !owner.simulates_preview() {
                    match owner
                        .preview_for_commit(
                            &crate::TransactionRead(tx.sql(), &step_reservations),
                            &scope,
                            &input,
                            preview_prepared[index].value(),
                        )
                        .await
                    {
                        Ok(output) => {
                            if owner.review_binding().is_some() {
                                reviewed.observe(
                                    index,
                                    registered,
                                    false,
                                    output.envelope(&op.key),
                                )?;
                            }
                        }
                        Err(error) => {
                            return Err(MissingCapability::owner_error(
                                tx.sql(),
                                registered.definition.key,
                                registered.definition.capability,
                                Some(&input),
                                &scope,
                                error,
                            )
                            .await)
                        }
                    }
                }
                let staged = prepared[index].as_ref();
                crate::file::require_staged(owner, &input, staged)?;
                let staged = staged.or(preview_prepared[index].value());
                if claimed.is_some() {
                    tx.track_step_records();
                }
                let commit_input = reviewed.commit_input(index, owner, &input)?;
                let result = match owner
                    .commit_prepared(&mut tx, &scope, &commit_input, staged)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        return Err(MissingCapability::owner_error(
                            tx.sql(),
                            registered.definition.key,
                            registered.definition.capability,
                            Some(&input),
                            &scope,
                            error,
                        )
                        .await);
                    }
                };
                let envelope = result.envelope(&op.key);
                if let Some(batch) = &claimed {
                    let changes = tx.take_step_records();
                    let mut reference = json!({"step": batch.row_indices[index]});
                    if registered.output["x-one-time-secret"] != true {
                        let step = crate::result_page::CommittedStep {
                            key: &op.key,
                            title: registered.definition.title,
                            owner,
                            input: &input,
                            output: &envelope["result"],
                        };
                        if let Some((kind, id)) = crate::receipt::written_record(
                            authority,
                            &self.registry,
                            &step,
                            &changes,
                        ) {
                            reference["kind"] = json!(kind);
                            reference["id"] = json!(id);
                            reference["workplace"] = json!(Workplace::capture(&scope));
                        } else if crate::privacy::is_company_key(&op.key) {
                            if let Some(id) = input
                                .get("company_id")
                                .or_else(|| input.get("id"))
                                .or_else(|| step.output.get("company_id"))
                                .and_then(Value::as_i64)
                                .filter(|id| *id > 0)
                            {
                                reference["kind"] = json!("company");
                                reference["id"] = json!(id);
                            }
                        }
                    }
                    review_refs.push(reference);
                }
                if let Some(event) = owner.audit_event(&op.key) {
                    audit_events.push(event);
                }
                committed.push(
                    json!({"index":index,"key":op.key,"created":owner.creates(),"result":envelope}),
                );
                resolved_inputs.push((registered.definition.title, owner, input));
            }
            // Reprove the credential and workplace after owner execution, including
            // eligibility changes made by operations in this write.
            let final_identity = self
                .workplace_proof(tx.sql(), async {
                    authority.verify(tx.sql()).await.map_err(Error::from)
                })
                .await?;
            let changes_desk = resolved_inputs.len() == 1
                && resolved_inputs[0]
                    .1
                    .changes_caller_desk(scope, &resolved_inputs[0].2);
            let final_scope =
                if let Some(company) = work_scope.current_company().filter(|_| !changes_desk) {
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
            let begins_workplace = operations.iter().any(|op| {
                self.registry
                    .operations
                    .get(op.key.as_str())
                    .is_some_and(|registered| match registered.definition.handler {
                        Handler::SafeWrite(owner) => owner.begins_caller_workplace(),
                        _ => false,
                    })
            });
            closing_proof(
                &identity,
                &PlanIdentity {
                    scope: final_scope.clone(),
                    credential_binding: final_identity.credential_binding,
                },
                begins_workplace,
                changes_desk,
                operations.len() > 1,
            )?;
            if let (Some(claim), Some(claimed)) = (review_commit, claimed.as_ref()) {
                let review_closed = crate::review_batches::record_batch(
                    tx.sql(),
                    &self.registry,
                    &work_scope,
                    claim,
                    operations,
                    &review_refs,
                    &claimed.row_indices,
                )
                .await?;
                let review_id = claim.selection.id.to_owned();
                let changed = claim.reviews.changed.clone();
                let reviews = claim.reviews.clone();
                let tenant = work_scope.tenant();
                let user = work_scope.user();
                tx.after_commit(move || {
                    let _ = changed.send(review_id);
                    if review_closed {
                        reviews.wake_page(tenant, user);
                    }
                });
            }
            let steps: Vec<crate::result_page::CommittedStep<'_>> = operations
                .iter()
                .zip(&committed)
                .zip(&resolved_inputs)
                .map(
                    |((op, entry), (title, owner, input))| crate::result_page::CommittedStep {
                        key: &op.key,
                        title,
                        owner: *owner,
                        input,
                        output: &entry["result"]["result"],
                    },
                )
                .collect();
            let resolved_links = crate::result_page::resolve_committed(
                tx.sql(),
                &self.registry.routes,
                &self.settings,
                &self.parties,
                &final_scope,
                &instance.origin,
                &steps,
            )
            .await?;
            for (entry, resolved) in committed.iter_mut().zip(&resolved_links) {
                if let Some(link) = resolved {
                    entry["path"] = json!(link.path);
                    entry["url"] = json!(link.url);
                }
            }
            let links = crate::result_page::collect_links(&resolved_links);
            Ok::<_, DoorError>((committed, links, audit_events))
        }
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        };
        let mut answer = json!({
            "results": committed,
            "next": crate::result_page::next_instruction(&links),
            "meta": {"content_notice": CONTENT_NOTICE},
        });
        if !links.is_empty() {
            answer["links"] = json!(links);
        }
        if save_without_review {
            if let Some(permission) = work_scope.agent().map(|agent| agent.permission()) {
                answer["agent_permission"] = json!(permission.code());
                answer["permission_label"] = json!(permission.label());
            }
        }
        if let Some(receipt) = receipt {
            let stored = match claimed {
                Some(batch) => json!({"review_rows":batch.row_indices}),
                None => self.stored_answer(operations, &answer),
            };
            if let Err(error) = receipt.save(tx.sql(), &work_scope, &stored).await {
                tx.rollback().await?;
                return Err(error.into());
            }
        }
        let commit_result = if audit_events.is_empty() {
            tx.commit().await
        } else {
            if audit_events.len() < operations.len() {
                audit_events.push("base.agent_api.write");
            }
            tx.commit_operations(&audit_events).await
        };
        if let Err(error) = commit_result {
            if error.commit_outcome_unknown() {
                return Err(bilibi_database::Error::UnrecoveredTransaction(
                    "The commit was sent to the database, but the connection ended before its outcome could be confirmed. Read the records before retrying.".into(),
                )
                .into());
            }
            return Err(error.into());
        }
        Ok(CompletedCommit::Write(answer))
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
/// The proof on this transaction still matches the scope the door sealed.
fn matching_binding(scope: &Scope, identity: &PlanIdentity) -> Result<String> {
    if scope_binding(scope) != scope_binding(&identity.scope) {
        return Err(bilibi_database::Error::Unauthorized.into());
    }
    if scope.agent().map(|agent| agent.permission())
        != identity.scope.agent().map(|agent| agent.permission())
    {
        return Err(bilibi_database::Error::Conflict.into());
    }
    binding(identity)
}
/// The company a channel's proof binds: a page works in its session's desk,
/// every other door names the company per request.
fn bound_company(scope: &Scope) -> Option<OrganisationId> {
    match scope.channel() {
        Channel::Web => scope.current_company(),
        Channel::Api | Channel::Mcp | Channel::Job => None,
    }
}
fn scope_binding(scope: &Scope) -> Value {
    binding_with(scope, scope.actor().person(), bound_company(scope))
}
fn binding_with(scope: &Scope, person: Option<PersonId>, company: Option<OrganisationId>) -> Value {
    json!([
        scope.tenant(),
        "user",
        scope.user(),
        person,
        company,
        scope.actor().organisation(),
        scope.actor().affiliation()
    ])
}
pub(crate) fn binding(identity: &PlanIdentity) -> Result<String> {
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
/// The closing proof of a write: the identity that began it still stands.
/// `begins_workplace` is an owner's declaration
/// ([`crate::WriteHandler::begins_caller_workplace`]): then a caller who had
/// no Person or desk may end with one, and nothing else may differ. `shared`
/// says other steps ran in the same plan; those were reviewed for a caller
/// without it, so the first desk must be a plan of its own.
pub(crate) fn closing_proof(
    began: &PlanIdentity,
    ended: &PlanIdentity,
    begins_workplace: bool,
    changes_desk: bool,
    shared: bool,
) -> Result<()> {
    let (first, last) = (binding(began)?, binding(ended)?);
    if first == last {
        return Ok(());
    }
    // A fact the caller began with must still be the same one; a fact the
    // caller began without is left out of the comparison.
    let without_new = binding_with(
        &ended.scope,
        began
            .scope
            .actor()
            .person()
            .and(ended.scope.actor().person()),
        if changes_desk {
            bound_company(&began.scope)
        } else {
            bound_company(&began.scope).and(bound_company(&ended.scope))
        },
    );
    if !(begins_workplace || changes_desk)
        || began.credential_binding != ended.credential_binding
        || scope_binding(&began.scope) != without_new
    {
        return Err(bilibi_database::Error::Unauthorized.into());
    }
    if shared {
        return Err(bilibi_database::Error::Refused(
            "Your own first desk needs a plan of its own. Commit it alone, then plan the rest."
                .into(),
        )
        .into());
    }
    Ok(())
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
pub(super) fn canonical(value: &Value) -> Value {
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
