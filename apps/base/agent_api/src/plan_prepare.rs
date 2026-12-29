//! Out-of-transaction preparation for plan previews and commits (ADR 38).
use crate::{
    input::step_scope,
    plan_work_company::WorkplaceSource,
    plans::{CommitReview, PlanAuthority, PlannedOperation, Plans, PreviewTransaction},
    ContractFileRef, Error, Handler, Result, WriteHandler, MAX_CONTRACT_FILES,
};
use bilibi_database::Db;
use bilibi_system_instance::Instance;
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::collections::BTreeMap;

/// What a step's [`WriteHandler::prepare_preview`] answered before any
/// transaction opened.
#[derive(Clone, Default)]
pub(crate) enum PreviewFacts {
    /// The owner prepared nothing, or the preview itself answers why.
    #[default]
    Nothing,
    Ready(Value),
    /// A file-accepting owner refused the input. The preview answers with
    /// this, so the caller sees why its file was refused.
    Refused(BTreeMap<String, Vec<String>>),
}

impl PreviewFacts {
    pub(crate) fn value(&self) -> Option<&Value> {
        match self {
            Self::Ready(value) => Some(value),
            Self::Nothing | Self::Refused(_) => None,
        }
    }

    fn from_answer(owner: &dyn WriteHandler, answer: Result<Option<Value>>) -> Result<Self> {
        match answer {
            Ok(value) => Ok(value.map_or(Self::Nothing, Self::Ready)),
            Err(Error::InvalidInput(fields)) if owner.accepts_files() => Ok(Self::Refused(fields)),
            Err(
                Error::InvalidInput(_)
                | Error::Backend(
                    bilibi_database::Error::Forbidden
                    | bilibi_database::Error::Conflict
                    | bilibi_database::Error::Stale { .. }
                    | bilibi_database::Error::Invalid
                    | bilibi_database::Error::NotFound,
                ),
            ) => Ok(Self::Nothing),
            Err(error) => Err(error),
        }
    }
}

impl Plans {
    /// Owners that prepare external or disk facts before preview/commit
    /// transactions run, for independent steps.
    fn preview_stagers(
        &self,
        operations: &[PlannedOperation],
    ) -> Vec<Option<&'static dyn WriteHandler>> {
        (0..operations.len())
            .map(|index| {
                let registered = self
                    .registry
                    .operations
                    .get(operations[index].key.as_str())?;
                let Handler::SafeWrite(owner) = registered.definition.handler else {
                    return None;
                };
                let independent =
                    crate::plan_references::collect(&self.registry, operations, index)
                        .is_ok_and(|references| references.is_empty());
                (owner.prepares_preview_input(&operations[index].input) && independent)
                    .then_some(owner)
            })
            .collect()
    }

    /// Owners that stage work before the write ([`WriteHandler::prepare`]),
    /// for independent steps.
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
                (owner.prepares_input(&operations[index].input) && independent).then_some(owner)
            })
            .collect()
    }

    /// Runs [`WriteHandler::prepare_preview`] outside any open transaction and
    /// with the database connection released, after checking authority, shape
    /// and per-step admission in a short rolled-back transaction.
    pub(crate) async fn prepare_previews(
        &self,
        db: &mut Db,
        scope: Option<&Scope>,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: Option<CommitReview>,
        source: &mut WorkplaceSource<'_>,
    ) -> Result<Vec<PreviewFacts>> {
        let stagers = self.preview_stagers(operations);
        let mut prepared = vec![PreviewFacts::default(); operations.len()];
        if stagers.iter().all(Option::is_none) {
            return Ok(prepared);
        }
        let (work_scope, eligible) = {
            let client = db
                .get_mut_to_read()
                .await
                .map_err(bilibi_database::Error::from)?;
            let client: &mut tokio_postgres::Client = client;
            let tx = client
                .transaction()
                .await
                .map_err(bilibi_database::Error::from)?;
            let identity = match scope {
                Some(scope) => self.verified(&tx, scope, authority).await?,
                None => {
                    self.workplace_proof(&tx, async {
                        authority.verify(&tx).await.map_err(Error::from)
                    })
                    .await?
                }
            };
            self.shape(&tx, &identity.scope, operations).await?;
            let work_scope = self
                .workplace_proof(
                    &tx,
                    self.plan_scope(
                        &tx,
                        scope.unwrap_or(&identity.scope),
                        &identity.scope,
                        operations,
                        *source,
                    ),
                )
                .await?;
            *source =
                WorkplaceSource::Plan(crate::plan_work_company::Workplace::capture(&work_scope));
            if review == Some(CommitReview::WithoutReview)
                && !self.may_skip_review(&work_scope, operations)
            {
                let instance = Instance::resolve(&self.settings, &tx).await?;
                return Err(Error::ReviewRequired {
                    settings_url: crate::settings_url(&instance),
                });
            }
            let mut eligible = vec![false; operations.len()];
            for (index, owner) in stagers.iter().enumerate() {
                if owner.is_none() {
                    continue;
                }
                let op = &operations[index];
                let Some(registered) = self.registry.operations.get(op.key.as_str()) else {
                    continue;
                };
                if !registered.definition.channels.allows(work_scope.channel()) {
                    continue;
                }
                if crate::schema::validate(&registered.input, &op.input).is_err() {
                    continue;
                }
                if crate::authorize_target(
                    &tx,
                    &step_scope(&work_scope, &op.input),
                    registered.definition.capability,
                    &op.input,
                )
                .await
                .is_ok()
                {
                    eligible[index] = true;
                }
            }
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
            (work_scope, eligible)
        };
        db.release();
        for ((slot, owner), (index, op)) in prepared
            .iter_mut()
            .zip(stagers)
            .zip(operations.iter().enumerate())
        {
            if !eligible[index] {
                continue;
            }
            let Some(owner) = owner else {
                continue;
            };
            db.release();
            let scope = step_scope(&work_scope, &op.input);
            let answer = owner.prepare_preview(db, &scope, &op.input).await;
            *slot = PreviewFacts::from_answer(owner, answer)?;
            db.release();
        }
        Ok(prepared)
    }

    /// `prepare_previews` for `submit`'s single operation.
    pub(crate) async fn prepare_preview_one(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        op: &PlannedOperation,
    ) -> Result<PreviewFacts> {
        let operations = std::slice::from_ref(op);
        let Some(Some(owner)) = self.preview_stagers(operations).pop() else {
            return Ok(PreviewFacts::Nothing);
        };
        let eligible = {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let client: &mut tokio_postgres::Client = client;
            let tx = client
                .transaction()
                .await
                .map_err(bilibi_database::Error::from)?;
            let identity = self.verified(&tx, scope, authority).await?;
            self.shape(&tx, &identity.scope, operations).await?;
            let eligible =
                self.registry
                    .operations
                    .get(op.key.as_str())
                    .is_some_and(|registered| {
                        registered.definition.channels.allows(scope.channel())
                            && crate::schema::validate(&registered.input, &op.input).is_ok()
                    });
            let eligible = if eligible {
                let registered = &self.registry.operations[op.key.as_str()];
                crate::authorize_target(&tx, scope, registered.definition.capability, &op.input)
                    .await
                    .is_ok()
            } else {
                false
            };
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
            eligible
        };
        db.release();
        if !eligible {
            return Ok(PreviewFacts::Nothing);
        }
        let answer = owner.prepare_preview(db, scope, &op.input).await;
        let prepared = PreviewFacts::from_answer(owner, answer)?;
        db.release();
        Ok(prepared)
    }

    /// What each step's owner staged for `commit`, by step. When an owner
    /// prepares, commit's own checks run first (the authority, the plan's
    /// shape, its workplace and every owner preview) in a transaction that is
    /// rolled back, and its connection is released before any owner
    /// prepares: a plan commit would refuse stages nothing, and no owner
    /// waits on a second connection while this door holds one.
    pub(crate) async fn prepared(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        operations: &[PlannedOperation],
        review: CommitReview,
        review_commit: Option<&crate::review_batches::ReviewCommit<'_>>,
        preview_prepared: &[PreviewFacts],
        source: WorkplaceSource<'_>,
        reviewed: Option<&crate::review_binding::Bindings>,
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
            if scope.agent().map(|agent| agent.permission())
                != identity.scope.agent().map(|agent| agent.permission())
            {
                return Err(bilibi_database::Error::Conflict.into());
            }
            self.shape(&tx, &identity.scope, operations).await?;
            let work_scope = self
                .workplace_proof(
                    &tx,
                    self.plan_scope(&tx, scope, &identity.scope, operations, source),
                )
                .await?;
            if review == CommitReview::WithoutReview
                && !self.may_skip_review(&work_scope, operations)
            {
                let instance = Instance::resolve(&self.settings, &tx).await?;
                return Err(Error::ReviewRequired {
                    settings_url: crate::settings_url(&instance),
                });
            }
            if let Some(claim) = review_commit {
                crate::review_batches::verify_and_claim(
                    &tx,
                    &self.registry,
                    &work_scope,
                    operations,
                    &claim.selection,
                    false,
                )
                .await?;
            }
            use crate::review_binding::Pass;
            let mut bindings = reviewed.map_or(Pass::Unbound, Pass::Verify);
            let (results, valid, _) = self
                .previews(
                    PreviewTransaction::Plain(&mut tx),
                    &work_scope,
                    operations,
                    preview_prepared,
                    &mut bindings,
                )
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
                let scope = step_scope(&work_scope, &op.input);
                *slot = owner
                    .prepare_with_files(db, &scope, &op.input, authority, &[])
                    .await?;
            }
        }
        Ok(prepared)
    }

    /// `prepared` for `submit_with_files`'s one write: enforces file admission,
    /// runs the rolled-back pre-check transaction (authority, shape and owner
    /// preview on the caller's scope), then calls `prepare_with_files` with no
    /// connection held.
    pub(crate) async fn prepared_one_with_files(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        op: &PlannedOperation,
        preview_prepared: &PreviewFacts,
        files: &[ContractFileRef<'_>],
    ) -> Result<Option<Value>> {
        let operations = std::slice::from_ref(op);
        let owner = if !files.is_empty() {
            let registered = self
                .registry
                .operations
                .get(op.key.as_str())
                .ok_or(Error::UnknownOperation)?;
            let Handler::SafeWrite(owner) = registered.definition.handler else {
                return Err(Error::WritesNotEnabled);
            };
            if !owner.accepts_files() {
                return Err(crate::invalid(
                    "files",
                    "this operation does not accept uploaded files",
                ));
            }
            if files.len() > MAX_CONTRACT_FILES {
                return Err(crate::invalid(
                    "files",
                    format!("must contain at most {MAX_CONTRACT_FILES} files"),
                ));
            }
            if owner.inline_file_len(&op.input) > 0 {
                return Err(crate::invalid(
                    "files",
                    "cannot supply both inline files and uploaded files",
                ));
            }
            owner
        } else {
            let Some(Some(owner)) = self.stagers(operations).pop() else {
                return Ok(None);
            };
            owner
        };
        {
            let client = db.get_mut().await.map_err(bilibi_database::Error::from)?;
            let client: &mut tokio_postgres::Client = client;
            let mut tx = client
                .transaction()
                .await
                .map_err(bilibi_database::Error::from)?;
            let identity = self.verified(&tx, scope, authority).await?;
            if scope.agent().map(|agent| agent.permission())
                != identity.scope.agent().map(|agent| agent.permission())
            {
                return Err(bilibi_database::Error::Conflict.into());
            }
            self.shape(&tx, &identity.scope, operations).await?;
            let reservations = crate::PreviewReservations::default();
            self.preview_one(
                &mut PreviewTransaction::Plain(&mut tx),
                scope,
                op,
                &crate::PlanReferences::default(),
                &reservations,
                preview_prepared,
            )
            .await?;
            tx.rollback().await.map_err(bilibi_database::Error::from)?;
        }
        db.release();
        let staged = owner
            .prepare_with_files(db, scope, &op.input, authority, files)
            .await?;
        if staged.is_none() && !files.is_empty() {
            return Err(crate::file::not_stored());
        }
        Ok(staged)
    }
}
