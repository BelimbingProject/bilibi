//! Explicit business-write boundary. Nested owners share this transaction;
//! never commit an inner transaction or publish before the outer commit.
use crate::{Error, Result};
use serde_json::Value;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
};
use tokio_postgres::{Client, Transaction};

static NEXT_SAVEPOINT: AtomicU64 = AtomicU64::new(1);

fn savepoint_name(prefix: &str) -> String {
    let id = NEXT_SAVEPOINT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{id}")
}

pub type CaptureFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Attribution is supplied by the trusted session/worker adapter, never form data.
/// Database does not decide tenancy or authorization; F3 supplies sealed proofs.
#[derive(Clone, Debug)]
pub struct Principal {
    pub kind: String,
    pub id: String,
}
impl Principal {
    pub fn user(id: i64) -> Self {
        Self {
            kind: "user".into(),
            id: id.to_string(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct Context {
    pub tenant: i64,
    pub actor: Principal,
    pub impersonator: Option<Principal>,
    /// The role the actor acted in, recorded as the audit row's `actor_role`
    /// (`customer` for a portal account). Evidence only, never authority.
    pub actor_role: Option<String>,
    pub action: String,
    pub trace_id: String,
    /// The agent's self-reported `harness/model-version-effort`, already
    /// shape-checked by the agent edge. Evidence only, never authority.
    pub agent_self_report: Option<String>,
    /// Transport-observed client identity; evidence only.
    pub client_identity: Option<String>,
    /// The durable agent connection; evidence, never authority.
    pub agent_connection: Option<i64>,
    /// The actor's own tenant when it is not `tenant`: the platform operator
    /// running this tenant's setup from the operator console (ADR 36). Audit
    /// records it as the row's `actor_tenant_id`; `None` for an actor of this
    /// tenant. Evidence only, never authority.
    pub actor_tenant: Option<i64>,
    /// The AI Connect permission of an unapproved save. Evidence only, never authority.
    pub agent_permission: Option<String>,
}
impl Context {
    pub fn user(tenant: i64, user: i64, action: impl Into<String>) -> Self {
        Self {
            tenant,
            actor: Principal::user(user),
            impersonator: None,
            actor_role: None,
            action: action.into(),
            trace_id: uuid::Uuid::new_v4().to_string(),
            agent_self_report: None,
            client_identity: None,
            agent_connection: None,
            actor_tenant: None,
            agent_permission: None,
        }
    }
    /// A deployment command acting in one tenant as a named system principal
    /// (`create-owner`), where no account exists yet to act as. Audit records
    /// the principal's name; it is never an identity or a capability.
    pub fn system(tenant: i64, principal: &str, action: impl Into<String>) -> Self {
        Self {
            tenant,
            actor: Principal {
                kind: "system".into(),
                id: principal.into(),
            },
            impersonator: None,
            actor_role: None,
            action: action.into(),
            trace_id: uuid::Uuid::new_v4().to_string(),
            agent_self_report: None,
            client_identity: None,
            agent_connection: None,
            actor_tenant: None,
            agent_permission: None,
        }
    }
    fn validate(&self) -> Result<()> {
        if self.agent_connection.is_some_and(|id| id <= 0)
            || self.actor_tenant.is_some_and(|tenant| {
                tenant <= 0 || tenant == self.tenant || self.actor.kind != "user"
            })
            || (self.agent_permission.is_some() && self.agent_connection.is_none())
            || self
                .agent_permission
                .as_deref()
                .is_some_and(|permission| !matches!(permission, "review" | "skip_review" | "full"))
            || self.tenant <= 0
            || self.actor.kind.is_empty()
            || self.actor.id.is_empty()
            || self.action.is_empty()
            || self.trace_id.is_empty()
            || self
                .impersonator
                .as_ref()
                .is_some_and(|p| p.kind.is_empty() || p.id.is_empty())
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
#[derive(Debug)]
pub struct Change {
    pub kind: String,
    pub id: i64,
    pub old: Value,
    pub new: Value,
}

/// Audit owns redaction and persistence. Every implementation must use the
/// supplied transaction and return failures; capture cannot be best-effort.
pub trait Capture: Send + Sync {
    fn mutation<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        context: &'a Context,
        change: &'a Change,
    ) -> CaptureFuture<'a>;
    /// Bulk writes arrive as one slice so capture can batch its own SQL.
    /// The default records one change at a time.
    fn mutations<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        context: &'a Context,
        changes: &'a [Change],
    ) -> CaptureFuture<'a> {
        Box::pin(async move {
            for change in changes {
                self.mutation(tx, context, change).await?;
            }
            Ok(())
        })
    }
    fn action<'a>(&'a self, tx: &'a Transaction<'_>, context: &'a Context) -> CaptureFuture<'a>;
}

/// Shared registry service. Audit binds its capture once during installation.
/// Without a binding no business transaction can begin and boot is refused.
#[derive(Default)]
pub struct MutationBoundary {
    capture: OnceLock<Arc<dyn Capture>>,
}
impl MutationBoundary {
    pub fn bind_capture(&self, capture: Arc<dyn Capture>) -> bilibi_module_registry::Result<()> {
        self.capture.set(capture).map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate mutation capture binding".into(),
            )
        })
    }
    pub fn ready(&self) -> bilibi_module_registry::Result<()> {
        self.capture.get().map(|_| ()).ok_or_else(|| {
            bilibi_module_registry::RegistryError::Service("missing mutation capture".into())
        })
    }
    /// Run owner code in a savepoint of the caller's plain transaction. The
    /// savepoint is always rolled back, including on cancellation or panic.
    pub async fn simulate<T>(
        &self,
        tx: &mut Transaction<'_>,
        context: Context,
        work: impl AsyncFnOnce(&mut MutationTransaction<'_>) -> T,
    ) -> Result<T> {
        let capture = self.capture.get().cloned().ok_or(Error::Internal)?;
        simulate(tx, context, capture, work).await
    }
    pub async fn begin<'a>(
        &self,
        client: &'a mut Client,
        context: Context,
    ) -> Result<MutationTransaction<'a>> {
        crate::page_write::check(&context.action)?;
        self.begin_captured(client, context).await
    }
    pub fn adopt<'a>(
        &self,
        tx: Transaction<'a>,
        context: Context,
    ) -> Result<MutationTransaction<'a>> {
        crate::page_write::check(&context.action)?;
        let capture = self.capture.get().cloned().ok_or(Error::Internal)?;
        context.validate()?;
        Ok(MutationTransaction::from_transaction(tx, context, capture))
    }
    pub fn adopt_deployment<'a>(
        &self,
        tx: Transaction<'a>,
        context: Context,
    ) -> Result<MutationTransaction<'a>> {
        if context.actor.kind != "system" {
            return Err(Error::Forbidden);
        }
        self.adopt(tx, context)
    }
    /// A person's own view state (list columns, layouts), not business data:
    /// a page may write it without an operation contract (`page_write`).
    pub async fn begin_view_state<'a>(
        &self,
        client: &'a mut Client,
        context: Context,
    ) -> Result<MutationTransaction<'a>> {
        self.begin_captured(client, context).await
    }
    /// A read whose owner must commit audit evidence before returning data.
    /// The transaction may record evidence but must leave business data alone.
    pub async fn begin_audited_read<'a>(
        &self,
        client: &'a mut Client,
        context: Context,
    ) -> Result<MutationTransaction<'a>> {
        self.begin_captured(client, context).await
    }
    async fn begin_captured<'a>(
        &self,
        client: &'a mut Client,
        context: Context,
    ) -> Result<MutationTransaction<'a>> {
        let capture = self.capture.get().cloned().ok_or(Error::Internal)?;
        MutationTransaction::begin_with(client, context, capture).await
    }
}

#[must_use = "commit explicitly; dropping rolls back and discards callbacks"]
pub struct MutationTransaction<'a> {
    tx: Transaction<'a>,
    context: Context,
    capture: Arc<dyn Capture>,
    /// A `Mutex` keeps the transaction `Sync`, so an owner future that holds
    /// `&MutationTransaction` across an await (the Artifacts facade does) is `Send`.
    callbacks: std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    step_records: Option<Vec<(String, i64)>>,
    poisoned: bool,
    simulated: bool,
    continuation_failed: Arc<std::sync::atomic::AtomicBool>,
    /// Until this ends, a page load answers no access question from memory.
    _writing: crate::page_load::Writing,
}

async fn simulate<T>(
    tx: &mut Transaction<'_>,
    context: Context,
    capture: Arc<dyn Capture>,
    work: impl AsyncFnOnce(&mut MutationTransaction<'_>) -> T,
) -> Result<T> {
    context.validate()?;
    let name = savepoint_name("bilibi_owner_preview");
    let mut child =
        MutationTransaction::from_transaction(tx.savepoint(name.as_str()).await?, context, capture);
    child.simulated = true;
    let result = work(&mut child).await;
    child.rollback().await?;
    tx.batch_execute(&format!("RELEASE SAVEPOINT {name}"))
        .await?;
    Ok(result)
}

impl<'a> MutationTransaction<'a> {
    pub async fn begin_with(
        client: &'a mut Client,
        context: Context,
        capture: Arc<dyn Capture>,
    ) -> Result<Self> {
        context.validate()?;
        let tx = crate::timing::timed(client.transaction()).await?;
        Ok(Self::from_transaction(tx, context, capture))
    }

    fn from_transaction(tx: Transaction<'a>, context: Context, capture: Arc<dyn Capture>) -> Self {
        crate::page_write::note();
        Self {
            tx,
            context,
            capture,
            callbacks: std::sync::Mutex::new(Vec::new()),
            step_records: None,
            poisoned: false,
            simulated: false,
            continuation_failed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            _writing: crate::page_load::Writing::begin(),
        }
    }
    pub fn context(&self) -> &Context {
        &self.context
    }
    /// Owner SQL and locking participate in this transaction. Every business
    /// write must be paired with `record`; lifecycle SQL uses a separate seam.
    pub fn sql(&self) -> &Transaction<'a> {
        &self.tx
    }
    /// Run a preview on this write's connection, then roll back all its
    /// changes. The caller's transaction and its callbacks stay intact.
    pub async fn simulate<T>(
        &mut self,
        work: impl AsyncFnOnce(&mut MutationTransaction<'_>) -> T,
    ) -> Result<T> {
        let result = simulate(
            &mut self.tx,
            self.context.clone(),
            self.capture.clone(),
            work,
        )
        .await;
        if result.is_err() {
            self.poison();
        }
        result
    }
    /// Run one step inside an outer [`simulate`] savepoint, using a nested
    /// savepoint so later simulated steps observe its database writes on `Ok`
    /// while `after_commit` callbacks are discarded without running. On `Err`
    /// or poisoning, the nested savepoint rolls back and this simulated
    /// transaction stays clean for subsequent steps. Refused on a real
    /// (non-simulated) transaction.
    pub async fn simulate_step<T, E>(
        &mut self,
        context: Context,
        work: impl AsyncFnOnce(&mut MutationTransaction<'_>) -> std::result::Result<T, E>,
    ) -> Result<std::result::Result<T, E>> {
        if !self.simulated || self.poisoned || self.continuation_failed.load(Ordering::Acquire) {
            return Err(Error::Internal);
        }
        context.validate()?;
        let name = savepoint_name("bilibi_plan_step");
        let capture = self.capture.clone();
        let step = {
            let mut child = MutationTransaction::from_transaction(
                self.tx.savepoint(name.as_str()).await?,
                context,
                capture,
            );
            child.simulated = true;
            let outcome = work(&mut child).await;
            let poisoned = child.poisoned || child.continuation_failed.load(Ordering::Acquire);
            if outcome.is_ok() && !poisoned {
                match child.tx.commit().await {
                    Ok(()) => Ok((outcome, false)),
                    Err(error) => Err(error.into()),
                }
            } else {
                match child.rollback().await {
                    Ok(()) => Ok((outcome, true)),
                    Err(error) => Err(error),
                }
            }
        };
        let (outcome, rolled_back) = match step {
            Ok(pair) => pair,
            Err(error) => {
                self.poison();
                return Err(error);
            }
        };
        if rolled_back {
            if let Err(error) = self
                .tx
                .batch_execute(&format!("RELEASE SAVEPOINT {name}"))
                .await
            {
                self.poison();
                return Err(error.into());
            }
            match outcome {
                Err(error) => Ok(Err(error)),
                Ok(_) => Err(Error::Internal),
            }
        } else {
            Ok(outcome)
        }
    }
    /// Compose several audited owner methods on this boundary. An error or
    /// cancelled continuation permanently prevents commit, including when its
    /// caller catches the refusal after an earlier successful owner write.
    /// Nested writes still use `mutate`/`record`; changes are captured once.
    pub async fn coordinate<T, F>(&mut self, continuation: F) -> Result<T>
    where
        F: for<'b> FnOnce(&'b mut Self) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'b>>,
    {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Guard(Arc<AtomicBool>, bool);
        impl Drop for Guard {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.store(true, Ordering::Release);
                }
            }
        }
        if self.poisoned || self.continuation_failed.load(Ordering::Acquire) {
            return Err(Error::Internal);
        }
        let mut guard = Guard(self.continuation_failed.clone(), false);
        let result = continuation(self).await;
        guard.1 = result.is_ok();
        result
    }
    async fn record_operation(&mut self, action: &str) -> Result<()> {
        if self.poisoned
            || self
                .continuation_failed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::Internal);
        }
        self.poisoned = true;
        let mut context = self.context.clone();
        context.action = action.into();
        context.validate()?;
        let result = crate::timing::timed(self.capture.action(&self.tx, &context)).await;
        self.poisoned = result.is_err();
        result
    }

    pub fn track_step_records(&mut self) {
        self.step_records = Some(Vec::new());
    }

    pub fn take_step_records(&mut self) -> Vec<(String, i64)> {
        self.step_records.take().unwrap_or_default()
    }

    pub async fn record(&mut self, change: Change) -> Result<()> {
        if self.poisoned
            || self
                .continuation_failed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::Internal);
        }
        if change.kind.is_empty() || change.id <= 0 {
            self.poisoned = true;
            return Err(Error::Invalid);
        }
        // Cancellation while awaiting capture must also forbid commit.
        self.poisoned = true;
        let result =
            crate::timing::timed(self.capture.mutation(&self.tx, &self.context, &change)).await;
        self.poisoned = result.is_err();
        if result.is_ok() {
            if let Some(records) = &mut self.step_records {
                records.push((change.kind, change.id));
            }
        }
        result
    }
    /// Prefer `mutate` for owner writes: an owner/capture error permanently
    /// prevents commit, even if a caller catches the error. A write that
    /// reports no `Change` is `Error::Invalid`, so decide a refusal (a taken
    /// name, a stale version) with `sql()` before calling this, not inside it.
    pub async fn mutate<T, F>(&mut self, write: F) -> Result<T>
    where
        F: for<'b> FnOnce(
            &'b Transaction<'a>,
        )
            -> Pin<Box<dyn Future<Output = Result<(T, Vec<Change>)>> + Send + 'b>>,
    {
        if self.poisoned
            || self
                .continuation_failed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(Error::Internal);
        }
        // A timed-out/cancelled owner future may already have performed SQL.
        // Leave the transaction poisoned until the write and capture finish.
        self.poisoned = true;
        let result = crate::timing::timed(write(&self.tx)).await;
        match result {
            Ok((value, changes)) => {
                if changes.is_empty()
                    || changes
                        .iter()
                        .any(|change| change.kind.is_empty() || change.id <= 0)
                {
                    self.poisoned = true;
                    return Err(Error::Invalid);
                }
                // Stay poisoned while capture runs; cancellation forbids commit.
                let result =
                    crate::timing::timed(self.capture.mutations(&self.tx, &self.context, &changes))
                        .await;
                self.poisoned = result.is_err();
                if result.is_ok() {
                    if let Some(records) = &mut self.step_records {
                        records.extend(changes.into_iter().map(|change| (change.kind, change.id)));
                    }
                }
                result.map(|()| value)
            }
            Err(error) => {
                self.poisoned = true;
                Err(error)
            }
        }
    }
    /// A refusal an owner decides after its write (a rule over values the
    /// write just changed): the transaction can no longer commit, even if a
    /// caller catches the error.
    pub fn poison(&mut self) {
        self.poisoned = true;
    }
    /// In-process, infallible fan-out only. Durable work belongs in a
    /// transactionally inserted queue/outbox, not in these callbacks.
    pub fn after_commit(&mut self, callback: impl FnOnce() + Send + 'static) {
        self.callbacks
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Box::new(callback));
    }
    pub async fn rollback(self) -> Result<()> {
        if self.poisoned
            || self
                .continuation_failed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            if !matches!(
                tokio::time::timeout(std::time::Duration::from_millis(250), self.tx.rollback())
                    .await,
                Ok(Ok(()))
            ) {
                return Err(Error::UnrecoveredTransaction(
                    "Transaction rollback could not be confirmed.".into(),
                ));
            }
        } else {
            self.tx.rollback().await?;
        }
        Ok(())
    }
    pub async fn commit(self) -> Result<()> {
        self.commit_checked(|| Ok(())).await
    }

    pub async fn commit_checked(self, before_commit: impl FnOnce() -> Result<()>) -> Result<()> {
        self.finish_commit(before_commit, true).await
    }

    pub async fn commit_operations(mut self, actions: &[&str]) -> Result<()> {
        if actions.is_empty() {
            self.rollback().await?;
            return Err(Error::Invalid);
        }
        for action in actions {
            if let Err(error) = self.record_operation(action).await {
                let _ = self.rollback().await;
                return Err(error);
            }
        }
        self.finish_commit(|| Ok(()), false).await
    }

    async fn finish_commit(
        self,
        before_commit: impl FnOnce() -> Result<()>,
        record_context: bool,
    ) -> Result<()> {
        if self.simulated
            || self.poisoned
            || self
                .continuation_failed
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.rollback().await?;
            return Err(Error::Internal);
        }
        if record_context {
            if let Err(error) =
                crate::timing::timed(self.capture.action(&self.tx, &self.context)).await
            {
                let _ = self.rollback().await;
                return Err(error);
            }
        }
        if let Err(error) = before_commit() {
            let _ = self.rollback().await;
            return Err(error);
        }
        crate::timing::timed(self.tx.commit()).await?;
        let callbacks = self
            .callbacks
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for callback in callbacks {
            callback();
        }
        Ok(())
    }
}
