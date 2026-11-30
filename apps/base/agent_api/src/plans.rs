//! Dry-run reviews and writes, with same-request record references.
//! Owners validate/lock reference facts and write through the outer audit transaction.
use crate::{Error, Handler, Registry, Result, WriteHandler, CONTENT_NOTICE};
use bilibi_database::{Context, Db, MutationBoundary};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Settings;
use bilibi_system::Instance;
use bilibi_tenancy::{
    reaches_work_company, Authentication, Channel, ProofFuture, ReadClient, Scope,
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
    /// has "Save without asking me" turned on and no review card owns this
    /// commit, the audit facet still records `saved_without_review`.
    #[default]
    Standard,
    /// Committed from an active review card (`review_entries` or browser
    /// review page). Always recorded as reviewed (`saved_without_review = false`).
    ReviewedCard,
    /// Explicitly commits without a review card. Hard-refused with
    /// `Error::ReviewRequired` unless the connection's live
    /// "Save without asking me" setting is active on initial and final proof.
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
impl PlanAuthority for TenantSetup<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let identity = self.inner.verify(tx).await?;
            let scope = self
                .authentication
                .for_tenant_setup(tx, &identity.scope, self.tenant)
                .await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: identity.credential_binding,
            })
        })
    }
}

pub struct Plans {
    boundary: Arc<MutationBoundary>,
    registry: Arc<Registry>,
    settings: Arc<Settings>,
    authentication: Arc<Authentication>,
}

enum PreviewTransaction<'a, 'connection> {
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
    ) -> Self {
        Self {
            boundary,
            registry,
            settings,
            authentication,
        }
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
    async fn plan_scope(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        operations: &[PlannedOperation],
    ) -> Result<Scope> {
        // A tenant-setup scope has no workplace in the tenant it sets up: the
        // setup capabilities are tenant-wide (ADR 36).
        if scope.agent().is_none() || scope.setup_operator().is_some() {
            return Ok(scope.clone());
        }
        let mut explicit = None;
        for company in operations
            .iter()
            .filter_map(|op| op.input.get("company_id").and_then(Value::as_i64))
            .filter_map(|id| OrganisationId::new(id).ok())
        {
            if reaches_work_company(tx, scope, company).await? {
                if explicit.is_some_and(|selected| selected != company) {
                    return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                        "operations".into(),
                        vec!["must use one workplace per plan".into()],
                    )])));
                }
                explicit = Some(company);
            }
        }
        let needs_company = operations.iter().any(|op| {
            self.registry
                .operations
                .get(op.key.as_str())
                .is_none_or(|registered| match registered.definition.handler {
                    Handler::SafeWrite(owner) => owner.requires_work_company(),
                    _ => true,
                })
        });
        let Some(company) = explicit.or_else(|| scope.current_company()) else {
            return if needs_company {
                Err(bilibi_database::Error::Forbidden.into())
            } else {
                Ok(scope.clone())
            };
        };
        self.authentication
            .reprove_work_company(tx, scope, company)
            .await
            .map_err(Error::from)
    }
    async fn workplace_proof<T>(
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
        let client = db.get().await.map_err(bilibi_database::Error::from)?;
        self.authentication
            .for_tenant_setup(&**client, scope, tenant)
            .await
            .map_err(Error::from)
    }
    /// The installation every plan and commit names (`instance` in both
    /// answers), so the person's review says where the change lands.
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
    async fn shape(&self, tx: &Transaction<'_>, operations: &[PlannedOperation]) -> Result<String> {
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
        let encoded = canonical(
            &serde_json::to_value(operations).map_err(|_| bilibi_database::Error::Invalid)?,
        )
        .to_string();
        if encoded.len() > 1_048_576 {
            return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                "operations".into(),
                vec!["must fit within 1 MiB".into()],
            )])));
        }
        Ok(encoded)
    }
    async fn previews(
        &self,
        mut tx: PreviewTransaction<'_, '_>,
        scope: &Scope,
        operations: &[PlannedOperation],
    ) -> Result<(Value, bool)> {
        let mut results = Vec::new();
        let mut valid = true;
        let reservations = crate::PreviewReservations::default();
        for (index, op) in operations.iter().enumerate() {
            let result = async {
                let references =
                    crate::plan_references::collect(&self.registry, operations, index)?;
                self.preview_one(&mut tx, scope, op, &references, &reservations)
                    .await
            }
            .await;
            match result {
                Ok(preview) => {
                    results.push(json!({"index":index,"key":op.key,"valid":true,"preview":preview}))
                }
                // Infrastructure errors must abort, including failed decision recording.
                Err(Error::Backend(error))
                    if !matches!(
                        error,
                        bilibi_database::Error::Forbidden
                            | bilibi_database::Error::Conflict
                            | bilibi_database::Error::Invalid
                            | bilibi_database::Error::NotFound
                    ) =>
                {
                    return Err(Error::Backend(error))
                }
                Err(error) => {
                    valid = false;
                    let reason = match &error {
                        Error::InvalidInput(fields) => {
                            json!({"code":"invalid_input","fields":fields})
                        }
                        Error::Backend(bilibi_database::Error::Conflict) => {
                            json!({"code":"rejected","reason":"record_changed"})
                        }
                        Error::Backend(bilibi_database::Error::Forbidden) => {
                            json!({"code":"missing_capability"})
                        }
                        Error::Backend(_) => json!({"code":"rejected"}),
                        _ => json!({"code":error.to_string()}),
                    };
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                }
            }
        }
        let results = json!(results);
        Ok((results, valid))
    }
    async fn preview_one(
        &self,
        tx: &mut PreviewTransaction<'_, '_>,
        scope: &Scope,
        op: &PlannedOperation,
        references: &crate::PlanReferences,
        reservations: &crate::PreviewReservations,
    ) -> Result<Value> {
        let registered = self
            .registry
            .operations
            .get(op.key.as_str())
            .ok_or(Error::UnknownOperation)?;
        if !registered.definition.channels.allows(scope.channel()) {
            return Err(Error::ChannelNotAllowed);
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
        crate::authorize_target(tx.sql(), scope, registered.definition.capability, &op.input)
            .await?;
        match registered.definition.handler {
            Handler::SafeWrite(owner) if references.is_empty() && owner.simulates_preview() => {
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
                            .simulate(tx, scope.mutation_context(op.key.clone()), async |child| {
                                owner.simulate_preview(child, scope, &op.input).await
                            })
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
            Handler::SafeWrite(owner) if references.is_empty() => Ok(owner
                .preview(
                    &crate::TransactionRead(tx.sql(), reservations),
                    scope,
                    &op.input,
                )
                .await?
                .envelope(&op.key)),
            Handler::SafeWrite(owner) => {
                let preview = owner
                    .preview_dependent(
                        &crate::TransactionRead(tx.sql(), reservations),
                        scope,
                        &op.input,
                        references,
                    )
                    .await?
                    .envelope(&op.key);
                Ok(
                    json!({"result":{"owner_preview":preview["result"],"references":references,"notice":"New record IDs and owner eligibility are checked when these steps save together."},"meta":preview["meta"]}),
                )
            }
            _ => Err(Error::WritesNotEnabled),
        }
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
        self.on_connection(db, async |client| {
            self.preview_on(client, authority, operations).await
        })
        .await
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
            .workplace_proof(&tx, self.plan_scope(&tx, &identity.scope, operations))
            .await?;
        let (results, valid) = self
            .previews(PreviewTransaction::Plain(&mut tx), &plan_scope, operations)
            .await?;
        let instance = Instance::resolve(&self.settings, &tx).await?;
        let mut shown_operations = json!(operations);
        if let Some(items) = shown_operations.as_array_mut() {
            for (index, operation) in items.iter_mut().enumerate() {
                if results[index]["valid"] != true {
                    operation["input"] = json!({});
                    continue;
                }
                if let Some(registered) = operation["key"]
                    .as_str()
                    .and_then(|key| self.registry.operations.get(key))
                {
                    crate::schema::scrub_write_only(&registered.input, &mut operation["input"]);
                }
            }
        }
        let mut response = json!({"valid":valid,"instance":instance.agent_json(),"work_company_id":plan_scope.current_company().map(OrganisationId::get),"operations":shown_operations,"results":results,"meta":{"content_notice":CONTENT_NOTICE}});
        if let Some(agent) = identity.scope.agent() {
            response["save_without_asking"] = json!(agent.save_without_asking());
            response["save_without_asking_until"] = json!(agent
                .save_without_asking_until()
                .and_then(crate::utc_rfc3339));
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
    /// under "Save without asking me").
    pub async fn commit_with_review(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: CommitReview,
    ) -> Result<Value> {
        if review == CommitReview::WithoutReview
            && !scope
                .agent()
                .is_some_and(|agent| agent.save_without_asking())
        {
            let instance = self.instance(db).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            });
        }
        let prepared = self
            .prepared(db, scope, authority, operations, review)
            .await?;
        self.on_connection(db, async |client| {
            self.commit_on(client, scope, authority, operations, &prepared, review)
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
        prepared: &[Option<Value>],
        review: CommitReview,
    ) -> Result<Value> {
        let save_without_review = match review {
            CommitReview::ReviewedCard => false,
            CommitReview::WithoutReview | CommitReview::Standard => scope
                .agent()
                .is_some_and(|agent| agent.save_without_asking()),
        };
        if review == CommitReview::WithoutReview && !save_without_review {
            let instance = Instance::resolve(&self.settings, client).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            });
        }
        let effective_scope = if save_without_review {
            scope.clone().saving_without_review()
        } else {
            scope.clone()
        };
        let context =
            self.transaction_context(&effective_scope, operations, "base.agent_api.write")?;
        let mut tx = self.boundary.begin(client, context).await?;
        let identity = self
            .workplace_proof(tx.sql(), async {
                authority.verify(tx.sql()).await.map_err(Error::from)
            })
            .await?;
        if scope_binding(&effective_scope) != scope_binding(&identity.scope) {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        let live_auto_save = identity
            .scope
            .agent()
            .is_some_and(|agent| agent.save_without_asking());
        if (review == CommitReview::WithoutReview || save_without_review) && !live_auto_save {
            let instance = Instance::resolve(&self.settings, tx.sql()).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            });
        }
        if review == CommitReview::Standard && !save_without_review && live_auto_save {
            return Err(bilibi_database::Error::Conflict.into());
        }
        let binding = binding(&identity)?;
        self.shape(tx.sql(), operations).await?;
        let work_scope = self
            .workplace_proof(
                tx.sql(),
                self.plan_scope(tx.sql(), &effective_scope, operations),
            )
            .await?;
        let (results, valid) = self
            .previews(
                PreviewTransaction::Mutation(&mut tx),
                &work_scope,
                operations,
            )
            .await?;
        if !valid {
            return Err(Error::PlanRejected(results));
        }
        let mut committed = Vec::new();
        for (index, op) in operations.iter().enumerate() {
            let registered = self
                .registry
                .operations
                .get(op.key.as_str())
                .ok_or(Error::UnknownOperation)?;
            let Handler::SafeWrite(owner) = registered.definition.handler else {
                return Err(Error::WritesNotEnabled);
            };
            let input = crate::plan_references::resolve(&registered.input, &op.input, &committed)?;
            crate::schema::validate(&registered.input, &input).map_err(Error::InvalidInput)?;
            let result = owner
                .commit_prepared(&mut tx, &work_scope, &input, prepared[index].as_ref())
                .await?;
            committed.push(json!({"index":index,"key":op.key,"created":owner.creates(),"result":result.envelope(&op.key)}));
        }
        // Reprove the credential and workplace after owner execution, including
        // eligibility changes made by operations in this write.
        let final_identity = self
            .workplace_proof(tx.sql(), async {
                authority.verify(tx.sql()).await.map_err(Error::from)
            })
            .await?;
        let disabling_auto_save = operations.iter().any(|op| {
            self.registry
                .operations
                .get(op.key.as_str())
                .is_some_and(|registered| match registered.definition.handler {
                    Handler::SafeWrite(owner) => owner.disables_save_without_asking(),
                    _ => false,
                })
        });
        if save_without_review
            && !disabling_auto_save
            && !final_identity
                .scope
                .agent()
                .is_some_and(|agent| agent.save_without_asking())
        {
            let instance = Instance::resolve(&self.settings, tx.sql()).await?;
            return Err(Error::ReviewRequired {
                settings_url: crate::settings_url(&instance),
            });
        }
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
        if binding
            != self::binding(&PlanIdentity {
                scope: final_scope,
                credential_binding: final_identity.credential_binding,
            })?
        {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        let instance = Instance::resolve(&self.settings, tx.sql()).await?;
        tx.commit().await?;
        let mut answer = json!({"instance":instance.agent_json(),"results":committed,"meta":{"content_notice":CONTENT_NOTICE}});
        if save_without_review {
            answer["saved_without_review"] = json!(true);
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
        let prepared = self.prepared_one(db, scope, authority, op).await?;
        self.on_connection(db, async |client| {
            self.submit_on(client, scope, authority, op, prepared.as_ref())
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
        prepared: Option<&Value>,
    ) -> Result<Value> {
        let context = self.transaction_context(scope, std::slice::from_ref(op), op.key.clone())?;
        let mut tx = self.boundary.begin(client, context).await?;
        let identity = self
            .workplace_proof(tx.sql(), async {
                authority.verify(tx.sql()).await.map_err(Error::from)
            })
            .await?;
        if scope_binding(scope) != scope_binding(&identity.scope) {
            return Err(bilibi_database::Error::Unauthorized.into());
        }
        let binding = binding(&identity)?;
        self.shape(tx.sql(), std::slice::from_ref(op)).await?;
        let reservations = crate::PreviewReservations::default();
        self.preview_one(
            &mut PreviewTransaction::Mutation(&mut tx),
            scope,
            op,
            &crate::PlanReferences::default(),
            &reservations,
        )
        .await?;
        let registered = self
            .registry
            .operations
            .get(op.key.as_str())
            .ok_or(Error::UnknownOperation)?;
        let Handler::SafeWrite(owner) = registered.definition.handler else {
            return Err(Error::WritesNotEnabled);
        };
        let result = owner
            .commit_prepared(&mut tx, scope, &op.input, prepared)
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
    /// The owners of `operations` that stage work before the write
    /// ([`WriteHandler::prepare`]), by step: one that prepares, for a step
    /// whose input names no earlier step's new record.
    fn stagers(&self, operations: &[PlannedOperation]) -> Vec<Option<&'static dyn WriteHandler>> {
        (0..operations.len())
            .map(|index| {
                let registered = self
                    .registry
                    .operations
                    .get(operations[index].key.as_str())?;
                let Handler::SafeWrite(owner) = registered.definition.handler else {
                    return None;
                };
                // A malformed reference stages nothing: the checks report it
                // on its step.
                let independent =
                    crate::plan_references::collect(&self.registry, operations, index)
                        .is_ok_and(|references| references.is_empty());
                (owner.prepares() && independent).then_some(owner)
            })
            .collect()
    }
    /// What each step's owner staged for `commit`, by step. When an owner
    /// prepares, commit's own checks run first (the authority, the plan's
    /// shape, its workplace and every owner preview) in a transaction that is
    /// rolled back, and its connection is released before any owner
    /// prepares: a plan commit would refuse stages nothing, and no owner
    /// waits on a second connection while this door holds one.
    async fn prepared(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: CommitReview,
    ) -> Result<Vec<Option<Value>>> {
        let stagers = self.stagers(operations);
        let mut prepared = vec![None; operations.len()];
        if stagers.iter().all(Option::is_none) {
            return Ok(prepared);
        }
        let work_scope = {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let client: &mut tokio_postgres::Client = client;
            let mut tx = client
                .transaction()
                .await
                .map_err(bilibi_database::Error::from)?;
            let identity = self.verified(&tx, scope, authority).await?;
            if review == CommitReview::WithoutReview
                && !identity
                    .scope
                    .agent()
                    .is_some_and(|agent| agent.save_without_asking())
            {
                let instance = Instance::resolve(&self.settings, &tx).await?;
                return Err(Error::ReviewRequired {
                    settings_url: crate::settings_url(&instance),
                });
            }
            self.shape(&tx, operations).await?;
            let work_scope = self
                .workplace_proof(&tx, self.plan_scope(&tx, scope, operations))
                .await?;
            let (results, valid) = self
                .previews(PreviewTransaction::Plain(&mut tx), &work_scope, operations)
                .await?;
            if !valid {
                return Err(Error::PlanRejected(results));
            }
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
            work_scope
        };
        for ((slot, owner), op) in prepared.iter_mut().zip(stagers).zip(operations) {
            if let Some(owner) = owner {
                db.release();
                *slot = owner.prepare(db, &work_scope, &op.input).await?;
            }
        }
        Ok(prepared)
    }
    /// `prepared` for `submit`'s one write: its checks (the authority, the
    /// shape and the owner's preview, on the caller's scope), then the
    /// owner's `prepare` with no connection held.
    async fn prepared_one(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        op: &PlannedOperation,
    ) -> Result<Option<Value>> {
        let operations = std::slice::from_ref(op);
        let Some(Some(owner)) = self.stagers(operations).pop() else {
            return Ok(None);
        };
        {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let client: &mut tokio_postgres::Client = client;
            let mut tx = client
                .transaction()
                .await
                .map_err(bilibi_database::Error::from)?;
            self.verified(&tx, scope, authority).await?;
            self.shape(&tx, operations).await?;
            let reservations = crate::PreviewReservations::default();
            self.preview_one(
                &mut PreviewTransaction::Plain(&mut tx),
                scope,
                op,
                &crate::PlanReferences::default(),
                &reservations,
            )
            .await?;
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
        }
        db.release();
        owner.prepare(db, scope, &op.input).await
    }
    /// The authority proves the caller's own account, as commit checks it.
    async fn verified(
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
