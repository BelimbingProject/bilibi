//! Plan preview execution, carrying database state between steps inside one
//! rolled-back savepoint so multi-step plans preview and commit chained writes.
use crate::{
    input::step_scope,
    plan_prepare::PreviewFacts,
    plan_references::{
        created_ids, lock_before_plan, name_links, resolve, runs_ahead, supported, Linked,
    },
    plans::{PlannedOperation, Plans},
    review_binding::Pass,
    DoorError, Error, Handler, MissingCapability, PlanReferences, PreviewReservations,
    RegisteredOperation, Result, WriteHandler,
};
use bilibi_database::Context;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::Transaction;

const PREVIEW_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '250ms'";
const RESET_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = DEFAULT";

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

struct AdmittedStep<'a> {
    registered: &'a RegisteredOperation,
    owner: &'static dyn WriteHandler,
    references: PlanReferences,
    /// Its links need the earlier steps to run ahead
    /// ([`Linked::RunAhead`]).
    waits: bool,
}

enum StepAdmission<'a> {
    Admitted(AdmittedStep<'a>),
    Failed(Value),
}

struct SimulatedPreview<'a> {
    scope: &'a Scope,
    operations: &'a [PlannedOperation],
    admissions: &'a [StepAdmission<'a>],
    reservations: &'a PreviewReservations<'a>,
    prepared: &'a [PreviewFacts],
    for_commit: bool,
}

struct CarryStep<'a> {
    index: usize,
    total: usize,
    op: &'a PlannedOperation,
    admitted: &'a AdmittedStep<'a>,
    reserved_credentials: bool,
    reserved_plan_locks: bool,
    prepared: Option<&'a Value>,
}

struct PreviewCall<'a> {
    scope: &'a Scope,
    step: &'a AdmittedStep<'a>,
    op: &'a PlannedOperation,
    reservations: &'a PreviewReservations<'a>,
    prepared: Option<&'a PreviewFacts>,
    for_commit: bool,
    carry_simulated: bool,
}

fn preview_error_reason(error: DoorError) -> Result<Value> {
    match error {
        DoorError::MissingCapability { details, .. } => Ok(details.plan_error_json()),
        // Infrastructure errors must abort, including failed decision recording.
        DoorError::Other(Error::Backend(error))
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
            Err(Error::Backend(error))
        }
        DoorError::Other(Error::TenantOff) => Err(Error::TenantOff),
        DoorError::Other(Error::Backend(bilibi_database::Error::Refused(why)))
            if why == "ai_tenant_off" =>
        {
            Err(Error::TenantOff)
        }
        DoorError::Other(Error::Backend(bilibi_database::Error::Forbidden) | Error::Forbidden) => {
            Ok(json!({"code":"missing_capability","message":"You may not do this."}))
        }
        // The door's own words for the same refusal, its class under `code`.
        DoorError::Other(error) => {
            let mut body = crate::refusal_body(&error);
            if let Some(object) = body.as_object_mut() {
                if let Some(code) = object.remove("error") {
                    object.insert("code".into(), code);
                }
                if object.get("message") == object.get("reason") {
                    object.remove("message");
                }
            }
            Ok(body)
        }
    }
}

/// A linked step's preview, with what each link stands for.
fn linked_preview(preview: &Value, references: &PlanReferences) -> Value {
    json!({"result":{"owner_preview":preview["result"],"references":references},"meta":preview["meta"]})
}
/// What a later step's link finds of `earlier` steps in a pass that ran none of
/// them: the refusal, if the step has one.
fn not_run(earlier: &[Value]) -> Vec<Value> {
    earlier
        .iter()
        .map(|result| match &result["error"] {
            Value::Null => Value::Null,
            refused => json!({"refused":refused}),
        })
        .collect()
}

fn step_context(
    scope: &Scope,
    owner: &dyn WriteHandler,
    input: &Value,
    action: &str,
) -> Result<Context> {
    let mut context = scope.mutation_context(action);
    if let Some(tenant) = owner.transaction_tenant(scope, input)? {
        if tenant <= 0 {
            return Err(bilibi_database::Error::Invalid.into());
        }
        context.tenant = tenant;
    }
    Ok(context)
}

fn simulation_context(
    scope: &Scope,
    admissions: &[StepAdmission<'_>],
    operations: &[PlannedOperation],
) -> Context {
    let mut context = scope.mutation_context("base.agent_api.write");
    for (admission, op) in admissions.iter().zip(operations) {
        let StepAdmission::Admitted(step) = admission else {
            continue;
        };
        if let Ok(Some(tenant)) = step.owner.transaction_tenant(scope, &op.input) {
            if tenant > 0 {
                context.tenant = tenant;
                break;
            }
        }
    }
    context
}

impl Plans {
    async fn admit_op<'a>(
        &'a self,
        tx: &Transaction<'_>,
        scope: &Scope,
        op: &PlannedOperation,
        references: PlanReferences,
    ) -> std::result::Result<AdmittedStep<'a>, DoorError> {
        let scope = &step_scope(scope, &op.input);
        let registered = self
            .registry
            .operations
            .get(op.key.as_str())
            .ok_or(Error::UnknownOperation)?;
        if !registered.definition.channels.allows(scope.channel()) {
            return Err(Error::ChannelNotAllowed.into());
        }
        let mut waits = false;
        if references.is_empty() {
            crate::schema::validate(&registered.input, &op.input).map_err(Error::InvalidInput)?;
        } else {
            if let Handler::SafeWrite(owner) = registered.definition.handler {
                waits = supported(
                    &self.registry,
                    registered,
                    owner,
                    &op.input,
                    &references,
                    "",
                )? == Linked::RunAhead;
            }
            crate::schema::validate_plan(
                &registered.input,
                &op.input,
                &references.paths().cloned().collect(),
            )
            .map_err(Error::InvalidInput)?;
        }
        crate::authorize_target_detailed(tx, scope, registered.definition.capability, &op.input)
            .await?;
        let Handler::SafeWrite(owner) = registered.definition.handler else {
            return Err(Error::WritesNotEnabled.into());
        };
        if !references.is_empty() {
            crate::file::refuse_files_on_linked_step(owner, &op.input)?;
        }
        Ok(AdmittedStep {
            registered,
            owner,
            references,
            waits,
        })
    }

    /// Preview a step whose links need the earlier steps' real records: put
    /// their IDs and versions in, prove the person may do this on them, and
    /// run the owner's ordinary preview.
    async fn preview_waiting(
        &self,
        sim_tx: &mut bilibi_database::MutationTransaction<'_>,
        plan: &SimulatedPreview<'_>,
        step: &AdmittedStep<'_>,
        op: &PlannedOperation,
        simulated_committed: &[Value],
    ) -> std::result::Result<Value, DoorError> {
        let schema = &step.registered.input;
        let input = resolve(schema, &op.input, simulated_committed)?;
        crate::schema::validate(schema, &input).map_err(Error::InvalidInput)?;
        // As the step will commit: on the scope of the input as planned.
        let scope = &step_scope(plan.scope, &op.input);
        let capability = step.registered.definition.capability;
        crate::authorize_target_detailed(sim_tx.sql(), scope, capability, &input).await?;
        let resolved = PlannedOperation {
            key: op.key.clone(),
            input,
        };
        let mut preview = self
            .dispatch_preview(
                &mut PreviewTransaction::Mutation(sim_tx),
                &PreviewCall {
                    scope,
                    step: &AdmittedStep {
                        registered: step.registered,
                        owner: step.owner,
                        references: PlanReferences::default(),
                        waits: false,
                    },
                    op: &resolved,
                    reservations: plan.reservations,
                    prepared: None,
                    for_commit: plan.for_commit,
                    carry_simulated: true,
                },
            )
            .await?;
        plan.reservations
            .forget_locks_on(&created_ids(&resolved.input, &step.references));
        name_links(
            &mut preview,
            &op.key,
            &self.registry,
            &step.references,
            simulated_committed,
        );
        Ok(linked_preview(&preview, &step.references))
    }

    /// Single preview dispatch path shared by single-step plans, browser
    /// submissions, and multi-step simulated previews.
    async fn dispatch_preview(
        &self,
        tx: &mut PreviewTransaction<'_, '_>,
        call: &PreviewCall<'_>,
    ) -> std::result::Result<Value, DoorError> {
        let (step, op) = (call.step, call.op);
        let scope = &step_scope(call.scope, &op.input);
        let owner = step.owner;
        if let Some(PreviewFacts::Refused(fields)) = call.prepared {
            return Err(Error::InvalidInput(fields.clone()).into());
        }
        let prepared = call.prepared.and_then(PreviewFacts::value);
        let preview = if step.references.is_empty() && owner.simulates_preview() {
            async {
                owner
                    .preflight_preview(
                        &crate::TransactionRead(tx.sql(), call.reservations),
                        scope,
                        &op.input,
                    )
                    .await?;
                let output = match (&mut *tx, call.carry_simulated) {
                    (PreviewTransaction::Mutation(sim_tx), true) => {
                        let context = step_context(scope, owner, &op.input, &op.key)?;
                        sim_tx
                            .simulate_step(context, async |child| {
                                owner.simulate_preview(child, scope, &op.input).await
                            })
                            .await??
                    }
                    (PreviewTransaction::Plain(plain_tx), _) => {
                        self.boundary
                            .simulate(
                                plain_tx,
                                scope.mutation_context(op.key.clone()),
                                async |child| owner.simulate_preview(child, scope, &op.input).await,
                            )
                            .await??
                    }
                    (PreviewTransaction::Mutation(mut_tx), false) => {
                        mut_tx
                            .simulate(async |child| {
                                owner.simulate_preview(child, scope, &op.input).await
                            })
                            .await??
                    }
                };
                Ok(output.envelope(&op.key))
            }
            .await
        } else if step.references.is_empty() && call.for_commit {
            owner
                .preview_for_commit(
                    &crate::TransactionRead(tx.sql(), call.reservations),
                    scope,
                    &op.input,
                    prepared,
                )
                .await
                .map(|output| output.envelope(&op.key))
        } else if step.references.is_empty() {
            owner
                .preview_prepared(
                    &crate::TransactionRead(tx.sql(), call.reservations),
                    scope,
                    &op.input,
                    prepared,
                )
                .await
                .map(|output| output.envelope(&op.key))
        } else {
            owner
                .preview_dependent(
                    &crate::TransactionRead(tx.sql(), call.reservations),
                    scope,
                    &op.input,
                    &step.references,
                )
                .await
                .map(|output| linked_preview(&output.envelope(&op.key), &step.references))
        };
        match preview {
            Ok(preview) => Ok(preview),
            Err(error) => Err(MissingCapability::owner_error(
                tx.sql(),
                step.registered.definition.key,
                step.registered.definition.capability,
                Some(&op.input),
                scope,
                error,
            )
            .await),
        }
    }

    /// Re-run Phase 1 admission and capability checks on the real write
    /// transaction after a separate rolled-back simulation preview succeeded,
    /// so authorization decision logs land on the committed transaction and any
    /// capability revoked in between fails closed.
    pub(crate) async fn admit_all(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        operations: &[PlannedOperation],
    ) -> Result<()> {
        let mut results = Vec::with_capacity(operations.len());
        let mut valid = true;
        for (index, op) in operations.iter().enumerate() {
            let checked: std::result::Result<AdmittedStep<'_>, DoorError> = async {
                let references =
                    crate::plan_references::collect(&self.registry, operations, index)?;
                self.admit_op(tx, scope, op, references).await
            }
            .await;
            match checked {
                Ok(_) => results.push(json!({"index":index,"key":op.key,"valid":true})),
                Err(error) => {
                    let reason = preview_error_reason(error)?;
                    valid = false;
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                }
            }
        }
        if !valid {
            self.registry
                .guide_steps(tx, scope, operations, &mut results)
                .await;
            return Err(Error::PlanRejected(json!(results)));
        }
        Ok(())
    }

    /// Plain preview pass with no intermediate simulated writes or extra locks.
    /// Returns `(results, valid, reservations, can_retry_simulated)`, where
    /// `can_retry_simulated` is true only when every step passed Phase 1
    /// admission, a later step failed Phase 2 preview, and at least one earlier
    /// step can safely carry its database state forward.
    pub(crate) async fn previews_plain(
        &self,
        mut tx: PreviewTransaction<'_, '_>,
        scope: &Scope,
        operations: &[PlannedOperation],
        prepared: &[PreviewFacts],
        bindings: &mut Pass<'_>,
    ) -> Result<(Value, bool, PreviewReservations<'static>, bool)> {
        let reservations = PreviewReservations::default();
        let for_commit = matches!(tx, PreviewTransaction::Mutation(_));
        let mut results = Vec::with_capacity(operations.len());
        let mut valid = true;
        let mut all_admitted = true;
        let mut has_carryable_earlier_step = false;
        for (index, op) in operations.iter().enumerate() {
            let admitted: std::result::Result<AdmittedStep<'_>, DoorError> = async {
                let references =
                    crate::plan_references::collect(&self.registry, operations, index)?;
                self.admit_op(tx.sql(), scope, op, references).await
            }
            .await;
            let step = match admitted {
                Ok(step) => step,
                Err(error) => {
                    let reason = preview_error_reason(error)?;
                    valid = false;
                    all_admitted = false;
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                    continue;
                }
            };
            let _ = reservations.take_account_credentials_touched();
            let _ = reservations.take_plan_locks_touched();
            let prepared_step = prepared.get(index);
            let result = if step.waits {
                // Only the simulated pass has the earlier steps' records; an
                // empty list there is what this pass knows.
                Err(
                    resolve(&step.registered.input, &op.input, &not_run(&results))
                        .err()
                        .unwrap_or_else(|| {
                            crate::invalid("$ref", "this step waits for an earlier one")
                        })
                        .into(),
                )
            } else {
                self.dispatch_preview(
                    &mut tx,
                    &PreviewCall {
                        scope,
                        step: &step,
                        op,
                        reservations: &reservations,
                        prepared: prepared_step,
                        for_commit,
                        carry_simulated: false,
                    },
                )
                .await
            };
            let reserved_credentials = reservations.take_account_credentials_touched();
            let reserved_plan_locks = reservations.take_plan_locks_touched();
            match result.and_then(|preview| {
                Ok(bindings.observe(
                    index,
                    step.registered,
                    &op.input,
                    !step.references.is_empty(),
                    preview,
                )?)
            }) {
                Ok(preview) => {
                    results
                        .push(json!({"index":index,"key":op.key,"valid":true,"preview":preview}));
                    if index + 1 < operations.len() {
                        let carry = CarryStep {
                            index,
                            total: operations.len(),
                            op,
                            admitted: &step,
                            reserved_credentials,
                            reserved_plan_locks,
                            prepared: prepared_step.and_then(PreviewFacts::value),
                        };
                        if step.owner.simulates_preview() || self.should_carry_forward(&carry) {
                            has_carryable_earlier_step = true;
                        }
                    }
                }
                Err(error) => {
                    let reason = preview_error_reason(error)?;
                    valid = false;
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                }
            }
        }
        let can_retry_simulated =
            operations.len() > 1 && !valid && all_admitted && has_carryable_earlier_step;
        // A commit answers the simulated pass's results instead of these.
        if !(for_commit && can_retry_simulated) {
            self.registry
                .guide_steps(tx.sql(), scope, operations, &mut results)
                .await;
        }
        Ok((json!(results), valid, reservations, can_retry_simulated))
    }

    pub(crate) async fn previews(
        &self,
        mut tx: PreviewTransaction<'_, '_>,
        scope: &Scope,
        operations: &[PlannedOperation],
        prepared: &[PreviewFacts],
        bindings: &mut Pass<'_>,
    ) -> Result<(Value, bool, PreviewReservations<'static>)> {
        if operations.len() <= 1 {
            let (results, valid, reservations, _) = self
                .previews_plain(tx, scope, operations, prepared, bindings)
                .await?;
            return Ok((results, valid, reservations));
        }
        let reservations = PreviewReservations::default();
        let for_commit = matches!(tx, PreviewTransaction::Mutation(_));

        // Phase 1: run per-step admission and capability checks on the outer
        // transaction so authorization decision logs survive the rolled-back
        // multi-step simulation savepoint.
        let mut admissions = Vec::with_capacity(operations.len());
        let mut valid = true;
        for (index, op) in operations.iter().enumerate() {
            let checked: std::result::Result<AdmittedStep<'_>, DoorError> = async {
                let references =
                    crate::plan_references::collect(&self.registry, operations, index)?;
                self.admit_op(tx.sql(), scope, op, references).await
            }
            .await;
            match checked {
                Ok(step) => admissions.push(StepAdmission::Admitted(step)),
                Err(error) => {
                    let reason = preview_error_reason(error)?;
                    valid = false;
                    admissions.push(StepAdmission::Failed(reason));
                }
            }
        }

        // Phase 2: preview each admitted step inside one outer rolled-back
        // savepoint, applying each safe intermediate step in a nested savepoint
        // so later steps preview against the updated database state.
        let sim_context = simulation_context(scope, &admissions, operations);
        let plan = SimulatedPreview {
            scope,
            operations,
            admissions: &admissions,
            reservations: &reservations,
            prepared,
            for_commit,
        };
        let (mut results, sim_valid) = match &mut tx {
            PreviewTransaction::Plain(plain_tx) => {
                self.boundary
                    .simulate(plain_tx, sim_context, async |sim_tx| {
                        self.previews_simulated(sim_tx, &plan, bindings).await
                    })
                    .await?
            }
            PreviewTransaction::Mutation(mut_tx) => {
                mut_tx
                    .simulate(async |sim_tx| self.previews_simulated(sim_tx, &plan, bindings).await)
                    .await?
            }
        }?;
        self.registry
            .guide_steps(tx.sql(), scope, operations, &mut results)
            .await;
        Ok((json!(results), valid && sim_valid, reservations))
    }

    async fn lock_before_simulation(
        &self,
        sim_tx: &mut bilibi_database::MutationTransaction<'_>,
        plan: &SimulatedPreview<'_>,
    ) -> Result<bool> {
        let mut ordered: Vec<(&str, usize, &AdmittedStep<'_>, &PlannedOperation)> = plan
            .admissions
            .iter()
            .zip(plan.operations)
            .enumerate()
            .filter_map(|(index, (admission, op))| match admission {
                StepAdmission::Admitted(step) => Some((step.owner.owner(), index, step, op)),
                StepAdmission::Failed(_) => None,
            })
            .collect();
        ordered.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
        let context = sim_tx.context().clone();
        let outcome = sim_tx
            .simulate_step(context, async |child| {
                child
                    .sql()
                    .batch_execute(PREVIEW_LOCK_TIMEOUT)
                    .await
                    .map_err(bilibi_database::Error::from)?;
                for (_, _, step, op) in ordered {
                    lock_before_plan(
                        step.owner,
                        child.sql(),
                        &step_scope(plan.scope, &op.input),
                        &op.input,
                        step.waits.then_some(&step.references),
                    )
                    .await?;
                }
                child
                    .sql()
                    .batch_execute(RESET_LOCK_TIMEOUT)
                    .await
                    .map_err(bilibi_database::Error::from)?;
                Ok::<(), Error>(())
            })
            .await?;
        match outcome {
            Ok(()) => Ok(true),
            Err(Error::Backend(ref error)) if error.is_retryable_lock_contention() => Ok(false),
            Err(error) => {
                let _ = preview_error_reason(DoorError::Other(error))?;
                Ok(false)
            }
        }
    }

    async fn previews_simulated(
        &self,
        sim_tx: &mut bilibi_database::MutationTransaction<'_>,
        plan: &SimulatedPreview<'_>,
        bindings: &mut Pass<'_>,
    ) -> Result<(Vec<Value>, bool)> {
        let mut results = Vec::with_capacity(plan.operations.len());
        let mut simulated_committed: Vec<Value> = Vec::with_capacity(plan.operations.len());
        let mut valid = true;
        let mut locks_taken = false;
        let mut carry_enabled = true;

        for (index, (op, admission)) in plan.operations.iter().zip(plan.admissions).enumerate() {
            let StepAdmission::Admitted(admitted) = admission else {
                if let StepAdmission::Failed(reason) = admission {
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                    simulated_committed.push(json!({"refused":reason}));
                }
                continue;
            };
            let prepared_step = plan.prepared.get(index);
            let _ = plan.reservations.take_account_credentials_touched();
            let _ = plan.reservations.take_plan_locks_touched();
            let preview_result = if admitted.waits {
                self.preview_waiting(sim_tx, plan, admitted, op, &simulated_committed)
                    .await
            } else {
                self.dispatch_preview(
                    &mut PreviewTransaction::Mutation(sim_tx),
                    &PreviewCall {
                        scope: plan.scope,
                        step: admitted,
                        op,
                        reservations: plan.reservations,
                        prepared: prepared_step,
                        for_commit: plan.for_commit,
                        carry_simulated: true,
                    },
                )
                .await
            };

            let reserved_credentials = plan.reservations.take_account_credentials_touched();
            let reserved_plan_locks = plan.reservations.take_plan_locks_touched();
            match preview_result.and_then(|preview| {
                Ok(bindings.observe(
                    index,
                    admitted.registered,
                    &op.input,
                    !admitted.references.is_empty(),
                    preview,
                )?)
            }) {
                Ok(preview) => {
                    results
                        .push(json!({"index":index,"key":op.key,"valid":true,"preview":preview}));
                    let step = CarryStep {
                        index,
                        total: plan.operations.len(),
                        op,
                        admitted,
                        reserved_credentials,
                        reserved_plan_locks,
                        prepared: prepared_step.and_then(PreviewFacts::value),
                    };
                    let carried = if carry_enabled && self.should_carry_forward(&step) {
                        if !locks_taken {
                            locks_taken = true;
                            carry_enabled = self.lock_before_simulation(sim_tx, plan).await?;
                        }
                        if carry_enabled {
                            self.carry_step_forward(
                                sim_tx,
                                plan.scope,
                                &step,
                                &simulated_committed,
                                bindings,
                            )
                            .await?
                        } else {
                            Value::Null
                        }
                    } else {
                        Value::Null
                    };
                    simulated_committed.push(carried);
                }
                Err(error) => {
                    let mut reason = preview_error_reason(error)?;
                    if admitted.waits {
                        name_links(
                            &mut reason,
                            &op.key,
                            &self.registry,
                            &admitted.references,
                            &simulated_committed,
                        );
                    }
                    valid = false;
                    results.push(json!({"index":index,"key":op.key,"valid":false,"error":reason}));
                    simulated_committed.push(json!({"refused":reason}));
                }
            }
        }

        Ok((results, valid))
    }

    fn should_carry_forward(&self, step: &CarryStep<'_>) -> bool {
        // Never run simulated writes on the last step (nothing follows it),
        // for the operations `runs_ahead` rules out, or for steps that lock
        // target account credentials or plan rows (whose canonical lock order
        // is established by commit). A lock on a record this plan creates does
        // not count (`forget_locks_on`).
        step.index + 1 < step.total
            && runs_ahead(
                step.admitted.registered,
                step.admitted.owner,
                &step.op.input,
            )
            && !step.reserved_credentials
            && !step.reserved_plan_locks
    }

    async fn carry_step_forward(
        &self,
        sim_tx: &mut bilibi_database::MutationTransaction<'_>,
        scope: &Scope,
        step: &CarryStep<'_>,
        simulated_committed: &[Value],
        bindings: &Pass<'_>,
    ) -> Result<Value> {
        let resolved = if step.admitted.references.is_empty() {
            step.op.input.clone()
        } else {
            let Ok(input) = resolve(
                &step.admitted.registered.input,
                &step.op.input,
                simulated_committed,
            ) else {
                return Ok(Value::Null);
            };
            if crate::schema::validate(&step.admitted.registered.input, &input).is_err() {
                return Ok(Value::Null);
            }
            input
        };
        let scope = &step_scope(scope, &step.op.input);
        let context = step_context(
            scope,
            step.admitted.owner,
            &resolved,
            "base.agent_api.write",
        )?;
        let input = bindings.commit_input(step.index, step.admitted.owner, &resolved)?;
        let outcome = sim_tx
            .simulate_step(context, async |child| {
                child
                    .sql()
                    .batch_execute(PREVIEW_LOCK_TIMEOUT)
                    .await
                    .map_err(bilibi_database::Error::from)?;
                let output = step
                    .admitted
                    .owner
                    .commit_prepared(child, scope, &input, step.prepared)
                    .await?;
                child
                    .sql()
                    .batch_execute(RESET_LOCK_TIMEOUT)
                    .await
                    .map_err(bilibi_database::Error::from)?;
                Ok::<_, Error>(output)
            })
            .await?;
        match outcome {
            Ok(result) => Ok(
                json!({"index":step.index,"key":step.op.key,"created":step.admitted.owner.creates(),"result":result.envelope(&step.op.key)}),
            ),
            // On lock contention (timeout or deadlock), step-up, or a business
            // refusal at commit (for example duplicate confirmation required on
            // create), the nested savepoint already rolled back cleanly; skip
            // carrying this step and keep its preview result intact.
            Err(Error::Backend(ref error)) if error.is_retryable_lock_contention() => {
                Ok(Value::Null)
            }
            Err(Error::Backend(bilibi_database::Error::StepUpRequired { .. })) => Ok(Value::Null),
            Err(error) => Ok(json!({"refused":preview_error_reason(DoorError::Other(error))?})),
        }
    }

    pub(crate) async fn preview_one(
        &self,
        tx: &mut PreviewTransaction<'_, '_>,
        scope: &Scope,
        op: &PlannedOperation,
        references: &PlanReferences,
        reservations: &PreviewReservations<'_>,
        prepared: &PreviewFacts,
    ) -> Result<Value> {
        let for_commit = matches!(tx, PreviewTransaction::Mutation(_));
        let step = self
            .admit_op(tx.sql(), scope, op, references.clone())
            .await
            .map_err(DoorError::into_error)?;
        self.dispatch_preview(
            tx,
            &PreviewCall {
                scope,
                step: &step,
                op,
                reservations,
                prepared: Some(prepared),
                for_commit,
                carry_simulated: false,
            },
        )
        .await
        .map_err(DoorError::into_error)
    }
}
