//! Step-up and audit edge for showing one stored encrypted value. The password prompt is replaced with
//! Base Step-up. The capability must be granted by name; the reveal is a
//! step-up operation on the installation floor, and every attempt is
//! recorded before plaintext can leave. No audit row, no value.
use crate::{
    access::reprove_in_tx,
    form::{self, Field, Plan, Step},
    COMPANY_SECRET_CHANGE, SECRET_VIEW,
};
use bilibi_audit::{record_action, Attribution};
use bilibi_authz::{decide, explicitly_granted};
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_settings::{Settings, Target};
use bilibi_step_up::StepUp;
use bilibi_tenancy::{NamedOrganisation, PartyProofs, Scope};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Showing a stored secret asks for the holder's second factor on every
/// tenant: it replaces the password the page used to ask for.
pub const STEP_UP: &str = "base.settings_editor.secret.reveal";
bilibi_step_up::declare!(
    "base/settings_editor",
    bilibi_step_up::Operation::new(STEP_UP, "Show a stored secret setting").floor()
);

pub enum Refusal {
    /// The step-up check refused (`Error::StepUpRequired`): the host sends
    /// the browser to confirm and back.
    StepUp(Error),
    AuditUnavailable,
    /// Not granted, not a visible stored secret, or the key is unavailable.
    Refused,
}

/// Presentation only: whether to draw "Show stored value". Reads without a
/// decision-log row; `reveal` decides again, logged, before acting. An
/// impersonated session or delegated non-operator never sees it: step-up never
/// accepts an operator for the borrowed account, and delegated company settings
/// keep secrets strictly write-only.
pub async fn available(
    client: &(impl GenericClient + Sync),
    plan: &Plan,
    settings: &Settings,
    scope: &Scope,
    operator: bool,
    target: Target,
) -> Result<bool> {
    Ok(operator
        && matches!(target, Target::Global)
        && settings.encryption_available()
        && scope.impersonator().is_none()
        && plan.capabilities.contains(SECRET_VIEW)
        && explicitly_granted(client, scope, SECRET_VIEW).await?)
}

/// Records a refused attempt that never reached the step-up check, such as a
/// forged request for a field the page did not offer.
pub async fn refuse(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
    key: &str,
) -> Result<()> {
    audit(client, scope, target, key, false).await
}

pub struct Reveal<'a> {
    pub settings: &'a Settings,
    pub step_up: &'a StepUp,
    pub operator: bool,
    pub target: Target,
}
impl Reveal<'_> {
    /// The plaintext of `key`'s stored global value, as text for the input.
    pub async fn reveal(
        &self,
        client: &(impl GenericClient + Sync),
        plan: &Plan,
        scope: &Scope,
        key: &str,
    ) -> std::result::Result<String, Refusal> {
        let result = self.attempt(client, plan, scope, key).await;
        match audit(client, scope, self.target, key, result.is_ok()).await {
            Ok(()) => result,
            Err(_) => Err(Refusal::AuditUnavailable),
        }
    }
    async fn attempt(
        &self,
        client: &(impl GenericClient + Sync),
        plan: &Plan,
        scope: &Scope,
        key: &str,
    ) -> std::result::Result<String, Refusal> {
        if !self.operator
            || !matches!(self.target, Target::Global)
            || !crate::access::is_operator_manager(client, scope)
                .await
                .unwrap_or(false)
        {
            return Err(Refusal::Refused);
        }
        let granted = scope.impersonator().is_none()
            && decide(client, scope, SECRET_VIEW)
                .await
                .is_ok_and(|decision| decision.allowed)
            && explicitly_granted(client, scope, SECRET_VIEW)
                .await
                .unwrap_or(false);
        let stored = plan.field(key).is_some_and(Field::revealable);
        if !granted || !stored || !self.settings.encryption_available() {
            return Err(Refusal::Refused);
        }
        match self
            .step_up
            .require(scope, STEP_UP, &format!("setting:{key}"))
            .await
        {
            Ok(()) => {}
            Err(error @ Error::StepUpRequired { .. }) => return Err(Refusal::StepUp(error)),
            Err(_) => return Err(Refusal::Refused),
        }
        match self.settings.get(client, scope, Target::Global, key).await {
            Ok(resolved) => Ok(match resolved.value {
                Value::String(text) => text,
                Value::Null => return Err(Refusal::Refused),
                other => other.to_string(),
            }),
            Err(_) => Err(Refusal::Refused),
        }
    }
}

/// One retained action per attempt, never with the value.
async fn audit(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    target: Target,
    key: &str,
    succeeded: bool,
) -> Result<()> {
    let (scope_type, scope_id) = match target {
        Target::Global => ("global", Value::Null),
        Target::Tenant => ("tenant", json!(scope.tenant())),
        Target::Company(id) => ("company", json!(id.get())),
        Target::User { .. } => ("user", json!(scope.user())),
    };
    let payload = json!({
        "setting_key": key.chars().take(255).collect::<String>(),
        "scope_type": scope_type,
        "scope_id": scope_id,
        "result": if succeeded { "succeeded" } else { "refused" },
    });
    record_action(
        client,
        &Attribution::from_scope(scope),
        None,
        "settings.secret.reveal",
        payload,
        true,
    )
    .await
    .map(|_| ())
    .map_err(|_| Error::Internal)
}

/// Services needed to persist a browser-only secret change without an attribute override.
pub struct SecretContext<'a> {
    pub boundary: &'a MutationBoundary,
    pub settings: &'a Settings,
    pub parties: &'a PartyProofs,
    pub step_up: &'a StepUp,
    /// Platform operator, as opposed to delegated company staff.
    pub operator: bool,
    /// The company being edited, if the target is one.
    pub company: Option<&'a NamedOrganisation>,
}

/// Saves or clears one encrypted setting directly from the browser form so
/// plaintext secrets never cross agent operations.
pub async fn save_secret(
    db: &mut Db,
    ctx: SecretContext<'_>,
    scope: &Scope,
    target: Target,
    audit_scope: &str,
    field: &Field,
    submitted: &str,
) -> Result<(usize, usize)> {
    let step = form::decide(field, submitted).map_err(Error::refused)?;
    if matches!(step, Step::Write(_)) && !ctx.settings.encryption_available() {
        return Err(Error::refused(
            "cannot be changed until the settings encryption key is configured",
        ));
    }
    if let Some(guard) = ctx.step_up.guarding_setting(field.key) {
        ctx.step_up
            .require(
                scope,
                guard.operation.key,
                &format!("setting:{}", field.key),
            )
            .await?;
    }
    if let (false, Target::Company(id), Step::Clear) = (ctx.operator, target, &step) {
        ctx.step_up
            .require(
                scope,
                COMPANY_SECRET_CHANGE,
                &format!("company-setting:{}:{}", id.get(), field.key),
            )
            .await?;
    }
    if matches!(step, Step::Skip) {
        return Ok((0, 0));
    }
    let client = db.get_mut().await?;
    let mut tx = ctx
        .boundary
        .begin(
            &mut *client,
            scope.mutation_context(format!("settings.{audit_scope}.save")),
        )
        .await?;
    if let Some(message) =
        reprove_in_tx(&tx, ctx.settings, ctx.parties, scope, ctx.company, &[field]).await?
    {
        return Err(Error::refused(message));
    }
    let counts = match step {
        Step::Write(value) => {
            ctx.settings
                .put(&mut tx, scope, target, field.key, value)
                .await?;
            (1, 0)
        }
        Step::Clear => {
            ctx.settings
                .delete(&mut tx, scope, target, field.key)
                .await?;
            (0, 1)
        }
        Step::Skip => (0, 0),
    };
    tx.commit().await?;
    Ok(counts)
}
