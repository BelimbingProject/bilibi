//! Structured authorization-refusal context for `missing_capability` responses
//! at agent doors (`/mcp` and `/api/v1`) and plan previews/commits.
//!
//! Non-leakage rule: never query business tables or confirm whether an
//! inaccessible tenant, company or record exists. `capability` and `scope` come
//! from the static vocabulary, `company_id` echoes only the caller's own input
//! or active working company, and `work_company_id` reflects only the caller's
//! own sealed scope.
use crate::Error;
use bilibi_authz::{Audience, CapabilityDefinition};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{ProofClient, Scope};
use serde_json::{json, Value};

/// Structured context attached to `missing_capability` errors returned to
/// callers on `/mcp`, `/api/v1`, and plan preview/commit step results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingCapability {
    /// Declared capability key required by the operation or guide (or `signed_in`).
    pub capability: Option<&'static str>,
    /// Static scope of the required capability (`tenant`, `company`, `platform`,
    /// `installation_owner`, `portal`, or `account`).
    pub scope: Option<&'static str>,
    /// Machine-readable reason explaining why the capability check failed at this scope.
    pub scope_reason: Option<&'static str>,
    /// Company ID evaluated for a company-scoped check (or supplied by the caller
    /// when an owner handler refused access). Never confirms company existence.
    pub company_id: Option<i64>,
    /// Caller's active working company from their own sealed scope, when relevant.
    pub work_company_id: Option<i64>,
    /// Short plain-language next step for the operator or agent.
    pub hint: String,
}

/// Result error for agent doors (`/mcp` and `/api/v1`) carrying structured
/// [`MissingCapability`] context while preserving the underlying [`Error`] for
/// non-door callers.
#[derive(Debug)]
pub enum DoorError {
    MissingCapability {
        details: Box<MissingCapability>,
        source: Box<Error>,
    },
    Other(Error),
}

impl DoorError {
    pub fn into_error(self) -> Error {
        match self {
            Self::MissingCapability { source, .. } => *source,
            Self::Other(source) => source,
        }
    }

    pub(crate) fn missing(details: MissingCapability, source: Error) -> Self {
        Self::MissingCapability {
            details: Box::new(details),
            source: Box::new(source),
        }
    }
}

impl From<Error> for DoorError {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

impl From<bilibi_database::Error> for DoorError {
    fn from(error: bilibi_database::Error) -> Self {
        Self::Other(Error::Backend(error))
    }
}

fn definition(capability: &str) -> Option<CapabilityDefinition> {
    bilibi_authz::vocabulary()
        .ok()
        .and_then(|v| v.capabilities.get(capability))
        .map(|owned| owned.definition)
}

fn scope_label(capability: &str, def: Option<CapabilityDefinition>) -> &'static str {
    if capability == crate::SIGNED_IN {
        return "account";
    }
    match def {
        Some(d) if d.audience == Audience::Owner => "installation_owner",
        Some(d) if d.is_platform() => "platform",
        Some(d) if d.audience == Audience::Portal => "portal",
        Some(d) if d.company_scoped => "company",
        _ => "tenant",
    }
}

fn input_company_id(input: Option<&Value>) -> Option<i64> {
    crate::input::explicit_company_id(input)
}

fn work_company_id(scope: &Scope) -> Option<i64> {
    scope.current_company().map(|id| id.get())
}

impl MissingCapability {
    /// Context from a live `bilibi_authz::decide_in_company` denial.
    pub(crate) fn from_decision(
        capability: &'static str,
        decision_reason: &str,
        input: Option<&Value>,
        scope: &Scope,
    ) -> Self {
        let def = definition(capability);
        let cap_scope = scope_label(capability, def);
        let company_scoped = def.is_some_and(|d| d.company_scoped);
        let input_company = input_company_id(input);
        let work_company = work_company_id(scope);
        let evaluated_company = company_scoped
            .then(|| input_company.or(work_company))
            .flatten();
        let reported_work_company = company_scoped.then_some(work_company).flatten();

        // While impersonating, avoid distinguishing whether the viewed account or
        // the operator held the explicit denial.
        let effective_reason =
            if decision_reason == "denied_explicitly" && scope.impersonator().is_some() {
                "denied_missing_capability"
            } else {
                decision_reason
            };

        let (scope_reason, hint) = match effective_reason {
            "denied_explicitly" => (
                "explicitly_denied",
                format!(
                    "Your account has an explicit deny on {capability}, which overrides role grants. Ask an administrator to remove the denial."
                ),
            ),
            "denied_platform_scope" => (
                "platform_scope_required",
                format!(
                    "{capability} is only available in the platform-operator tenant. Switch to the operator tenant to run this operation."
                ),
            ),
            "denied_owner_standing" => (
                "installation_owner_required",
                format!("{capability} requires the installation owner account."),
            ),
            "denied_audience" => (
                "wrong_audience",
                if def.is_some_and(|d| d.audience == Audience::Portal) {
                    format!("{capability} is only available to portal accounts.")
                } else {
                    format!("{capability} is only available to staff accounts.")
                },
            ),
            "denied_tenant_business_data" => (
                "tenant_business_data",
                format!(
                    "This call uses a tenant_id operator-setup scope, which only allows tenant setup operations and not business data ({capability}). Omit tenant_id or switch tenants with core.agent.tenant.switch."
                ),
            ),
            "denied_impersonation_reach" => (
                "impersonation_reach_denied",
                format!("{capability} requires full reach while impersonating."),
            ),
            "denied_invalid_actor_context" => (
                "invalid_actor_context",
                format!("The current tenant or account context cannot run {capability}."),
            ),
            "denied_missing_capability" if company_scoped => match evaluated_company {
                None => (
                    "missing_company_context",
                    format!(
                        "No working company is selected, and your account does not hold {capability} tenant-wide. Pass company_id, switch company with core.agent.company.switch, or ask an administrator to grant {capability}."
                    ),
                ),
                Some(company)
                    if input_company.is_some()
                        && work_company.is_some_and(|active| active != company) =>
                {
                    let active = work_company.unwrap_or(company);
                    (
                        "missing_grant",
                        format!(
                            "Your account does not hold {capability} for company {company} (active working company is {active}). Check company_id, switch company with core.agent.company.switch, or ask an administrator to grant {capability}."
                        ),
                    )
                }
                Some(company) if input_company.is_some() => (
                    "missing_grant",
                    format!(
                        "Your account does not hold {capability} for company {company}. Check company_id, or ask an administrator to grant {capability} for that company."
                    ),
                ),
                Some(company) => (
                    "missing_grant",
                    format!(
                        "Your account does not hold {capability} in your active working company (company {company}). Pass company_id, switch company with core.agent.company.switch, or ask an administrator to grant {capability}."
                    ),
                ),
            },
            "denied_missing_capability" if def.is_some_and(|d| d.is_platform()) => (
                "missing_grant",
                format!(
                    "Your account does not hold {capability} in the platform-operator tenant. Ask a platform administrator to grant {capability}."
                ),
            ),
            "denied_missing_capability" => (
                "missing_grant",
                format!(
                    "Your account does not hold {capability} in this tenant. Ask an administrator to grant {capability} through a role or direct permission."
                ),
            ),
            _ => (
                "missing_grant",
                format!("Your account is not permitted to use {capability} in the current scope."),
            ),
        };

        Self {
            capability: Some(capability),
            scope: Some(cap_scope),
            scope_reason: Some(scope_reason),
            company_id: evaluated_company,
            work_company_id: reported_work_company,
            hint,
        }
    }

    /// Context when a self-service (`signed_in`) contract refuses a non-user
    /// or operator-setup scope.
    pub(crate) fn for_signed_in(scope: &Scope) -> Self {
        let hint = if scope.setup_operator().is_some() {
            "Self-service operations cannot run under a tenant_id operator-setup scope. Omit tenant_id to run in your own tenant.".into()
        } else {
            "This operation requires a signed-in user account.".into()
        };
        Self {
            capability: Some(crate::SIGNED_IN),
            scope: Some("account"),
            scope_reason: Some("signed_in_account_required"),
            company_id: None,
            work_company_id: None,
            hint,
        }
    }

    /// Context for discovery (`describe` / `guide`) refusals without issuing
    /// extra database queries or decision-log entries.
    pub(crate) fn for_discovery(capability: &'static str, scope: &Scope) -> Self {
        if capability == crate::SIGNED_IN {
            return Self::for_signed_in(scope);
        }
        let def = definition(capability);
        let cap_scope = scope_label(capability, def);
        let company_scoped = def.is_some_and(|d| d.company_scoped);
        let work_company = work_company_id(scope);
        let evaluated_company = company_scoped.then_some(work_company).flatten();

        let (scope_reason, hint) = match def {
            Some(d) if scope.setup_operator().is_some() && !d.setup => (
                "tenant_business_data",
                format!(
                    "This call uses a tenant_id operator-setup scope, which only allows tenant setup operations and not business data ({capability}). Omit tenant_id or switch tenants with core.agent.tenant.switch."
                ),
            ),
            Some(d) if !d.admits(scope.actor().kind()) => (
                "wrong_audience",
                if d.audience == Audience::Portal {
                    format!("{capability} is only available to portal accounts.")
                } else {
                    format!("{capability} is only available to staff accounts.")
                },
            ),
            Some(d) if d.audience == Audience::Owner => (
                "installation_owner_required",
                format!("{capability} requires the installation owner account."),
            ),
            Some(d) if d.is_platform() => (
                "missing_grant",
                format!(
                    "Your account does not hold {capability} (requires platform-operator tenant access and the {capability} capability)."
                ),
            ),
            Some(d) if d.company_scoped => match work_company {
                None => (
                    "missing_company_context",
                    format!(
                        "No working company is selected, and your account does not hold {capability} tenant-wide. Switch company with core.agent.company.switch, or ask an administrator to grant {capability}."
                    ),
                ),
                Some(company) => (
                    "missing_grant",
                    format!(
                        "Your account does not hold {capability} in your active working company (company {company}). Switch company with core.agent.company.switch, or ask an administrator to grant {capability}."
                    ),
                ),
            },
            _ => (
                "missing_grant",
                format!(
                    "Your account does not hold {capability} in this tenant. Ask an administrator to grant {capability} through a role or direct permission."
                ),
            ),
        };

        Self {
            capability: Some(capability),
            scope: Some(cap_scope),
            scope_reason: Some(scope_reason),
            company_id: evaluated_company,
            work_company_id: evaluated_company,
            hint,
        }
    }

    /// The door's answer to an owner handler's error. A refused target names
    /// the company's required sign-in when the connection does not satisfy it.
    pub(crate) async fn owner_error(
        client: &dyn ProofClient,
        operation_key: &str,
        capability: &'static str,
        input: Option<&Value>,
        scope: &Scope,
        error: Error,
    ) -> DoorError {
        if !matches!(
            error,
            Error::Forbidden | Error::Backend(bilibi_database::Error::Forbidden)
        ) {
            return DoorError::Other(error);
        }
        let mut details = Self::for_owner_refusal(operation_key, capability, input, scope);
        if let Some(company) = input_company_id(input).and_then(|id| OrganisationId::new(id).ok()) {
            if let Ok(Some(refusal)) =
                bilibi_tenancy::connection_sign_in_refusal(client, scope, company).await
            {
                details.hint = refusal;
            }
        }
        DoorError::missing(details, error)
    }

    /// Context when the top-level capability check passed, and the owner
    /// handler refused access to the target (for example, another tenant,
    /// another company, or an additional owner-checked capability). Never
    /// confirms whether the target record or company exists.
    fn for_owner_refusal(
        operation_key: &str,
        capability: &'static str,
        input: Option<&Value>,
        scope: &Scope,
    ) -> Self {
        let def = definition(capability);
        let cap_scope = scope_label(capability, def);
        let company_scoped = def.is_some_and(|d| d.company_scoped);
        let input_company = input_company_id(input);
        let work_company = work_company_id(scope);
        let company_id = input_company.or_else(|| company_scoped.then_some(work_company).flatten());
        let reported_work_company = (company_scoped || input_company.is_some())
            .then_some(work_company)
            .flatten();

        let hint = if capability == crate::SIGNED_IN {
            format!(
                "Access to this target was refused for {operation_key}. Check that the target belongs to your account and current tenant."
            )
        } else if let Some(company) = input_company {
            format!(
                "Access to this target was refused for {operation_key} (requires {capability}, company_id {company}). Check that the target record and company are within your allowed scope, or ask an administrator to check your roles."
            )
        } else {
            format!(
                "Access to this target was refused for {operation_key} (requires {capability}). Check that the target belongs to a tenant or company your account can access, or ask an administrator to check your roles and any additional permissions required."
            )
        };

        Self {
            capability: Some(capability),
            scope: Some(cap_scope),
            scope_reason: Some("target_not_allowed"),
            company_id,
            work_company_id: reported_work_company,
            hint,
        }
    }

    /// Context when passing `tenant_id` for cross-tenant operator setup is
    /// refused before touching the target tenant.
    pub fn for_tenant_setup() -> Self {
        Self {
            capability: Some(bilibi_tenancy::SETUP),
            scope: Some("platform"),
            scope_reason: Some("tenant_setup_not_allowed"),
            company_id: None,
            work_company_id: None,
            hint: format!(
                "Passing tenant_id to manage another tenant's setup requires platform-operator access and {}. Omit tenant_id to work in your current tenant.",
                bilibi_tenancy::SETUP
            ),
        }
    }

    /// Plan preview/commit step error body, preserving `"code": "missing_capability"`.
    pub fn plan_error_json(&self) -> Value {
        let mut body = json!({"code": "missing_capability"});
        self.insert_fields(&mut body);
        body
    }

    /// Top-level `/mcp` and `/api/v1` refusal body, preserving
    /// `"error": "forbidden"` and `"reason": "missing_capability"`.
    pub fn door_error_json(&self) -> Value {
        let mut body = json!({"error": "forbidden", "reason": "missing_capability"});
        self.insert_fields(&mut body);
        body
    }

    fn insert_fields(&self, body: &mut Value) {
        let Some(object) = body.as_object_mut() else {
            return;
        };
        if let Some(capability) = self.capability {
            object.insert("capability".into(), json!(capability));
        }
        if let Some(scope) = self.scope {
            object.insert("scope".into(), json!(scope));
        }
        if let Some(scope_reason) = self.scope_reason {
            object.insert("scope_reason".into(), json!(scope_reason));
        }
        if let Some(company_id) = self.company_id {
            object.insert("company_id".into(), json!(company_id));
        }
        if let Some(work_company_id) = self.work_company_id {
            object.insert("work_company_id".into(), json!(work_company_id));
        }
        if !self.hint.is_empty() {
            object.insert("hint".into(), json!(self.hint));
        }
    }
}
