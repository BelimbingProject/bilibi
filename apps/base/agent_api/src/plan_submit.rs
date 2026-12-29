//! Single-operation submit path for browser forms (`Plans::submit` and
//! `Plans::submit_with_files`).
use crate::{
    plan_prepare::PreviewFacts,
    plans::{closing_proof, PlanAuthority, PlannedOperation, Plans, PreviewTransaction},
    ContractFileRef, Error, Handler, Result,
};
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde_json::Value;

impl Plans {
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
        self.submit_with_files(db, scope, authority, op, &[]).await
    }

    /// [`Plans::submit`] carrying borrowed files for a write contract that
    /// declares [`crate::WriteHandler::accepts_files`]. Out-of-transaction file
    /// staging runs inside [`crate::WriteHandler::prepare_with_files`] after
    /// authority, shape and preview checks pass.
    pub async fn submit_with_files(
        &self,
        db: &mut Db,
        scope: &Scope,
        authority: &dyn PlanAuthority,
        op: &PlannedOperation,
        files: &[ContractFileRef<'_>],
    ) -> Result<Value> {
        let preview_prepared = self.prepare_preview_one(db, scope, authority, op).await?;
        let prepared = self
            .prepared_one_with_files(db, scope, authority, op, &preview_prepared, files)
            .await?;
        self.on_connection(db, async |client| {
            self.submit_on(
                client,
                scope,
                authority,
                op,
                (&preview_prepared, prepared.as_ref()),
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
        prepared: (&PreviewFacts, Option<&Value>),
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
        let result = match async {
            // Keep pre-lock identity, shape, and preview checks unheld until
            // `lock_plan_credentials` locks delegated credentials and sessions
            // in canonical order.
            bilibi_tenancy::suspend_row_locks(tx.sql()).await?;
            let (identity, binding_key) = self
                .verify_plan_identity(tx.sql(), scope, authority, false)
                .await?;
            self.shape(tx.sql(), &identity.scope, std::slice::from_ref(op))
                .await?;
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
                &binding_key,
            )
            .await?;
            crate::file::require_staged(owner, &op.input, prepared)?;
            let result = owner
                .commit_prepared(
                    &mut tx,
                    scope,
                    &op.input,
                    prepared.or(preview_prepared.value()),
                )
                .await?;
            let final_identity = self
                .workplace_proof(tx.sql(), async {
                    authority.verify(tx.sql()).await.map_err(Error::from)
                })
                .await?;
            closing_proof(
                &identity,
                &final_identity,
                owner.begins_caller_workplace(),
                owner.changes_caller_desk(scope, &op.input),
                false,
            )?;
            Ok::<_, Error>(result)
        }
        .await
        {
            Ok(result) => result,
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        };
        if let Err(error) = tx.commit().await {
            if error.commit_outcome_unknown() {
                return Err(bilibi_database::Error::UnrecoveredTransaction(
                    "The commit was sent to the database, but the connection ended before its outcome could be confirmed. Read the records before retrying.".into(),
                )
                .into());
            }
            return Err(error.into());
        }
        Ok(result.envelope(&op.key))
    }
}
