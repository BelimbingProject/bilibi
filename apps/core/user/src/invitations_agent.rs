//! Member invitation operation contracts: the `/users/invite` page's write as
//! reviewed agent plans. One plan may carry several invitations; each runs
//! the page's checks, role grants (with their step-up) and email through
//! `UserService`, in the plan's one audited transaction.
use crate::{
    accounts::validate_email,
    contributions::{INVITE, LIST},
    memberships::{refuse_impersonating_invite, InvitationError},
    InvitationInput, UserService,
};
use bilibi_agent_api::{
    json::{Data, Output},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub(crate) const CREATE: &str = "core.user.invitation.create";
pub(crate) const REVOKE: &str = "core.user.invitation.revoke";
pub(crate) const RESEND: &str = "core.user.invitation.resend";

/// Authz's step-up operations a preassigned role asks for.
const STEP_UP_ROLE: &str = "base.authz.principal_role.set";
const STEP_UP_GRANT_ALL: &str = "base.authz.grant_all_role.assign";

static USERS: OnceLock<Arc<UserService>> = OnceLock::new();
pub(crate) fn bind(users: Arc<UserService>) -> bilibi_module_registry::Result<()> {
    USERS.set(users).map_err(|_| {
        bilibi_module_registry::RegistryError::Service(
            "duplicate invitation operation binding".into(),
        )
    })
}
fn users() -> bilibi_agent_api::Result<&'static Arc<UserService>> {
    Ok(USERS.get().ok_or(Error::Internal)?)
}

fn refusal(error: InvitationError) -> bilibi_agent_api::Error {
    match error {
        InvitationError::Validation(errors) => {
            let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for error in errors {
                fields
                    .entry(error.field.into())
                    .or_default()
                    .push(error.message);
            }
            bilibi_agent_api::Error::InvalidInput(fields)
        }
        InvitationError::Link => {
            bilibi_agent_api::invalid("invitation_id", "is not an open invitation")
        }
        InvitationError::DedicatedSignIn => Error::Refused(error.to_string()).into(),
        InvitationError::Access(error) => error.into(),
    }
}

/// Resolve the invitation's role codes and IDs against the roles the inviter
/// may give. Custom roles have an ID even when they have no code.
async fn invitation(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<(InvitationInput, Vec<bilibi_authz::roles::RoleSummary>)> {
    // When neither `roles` nor `role_ids` is passed, default to Staff when
    // the inviter may give it, as `/users/invite` starts with; an explicit
    // empty list sends no role.
    let omitted = input.get("roles").is_none_or(Value::is_null)
        && input.get("role_ids").is_none_or(Value::is_null);
    let codes = input["roles"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let ids = input["role_ids"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let offered = if codes.is_empty() && ids.is_empty() && !omitted {
        Vec::new()
    } else {
        users()?.grantable_roles(client, scope).await?
    };
    let mut roles: Vec<bilibi_authz::roles::RoleSummary> = Vec::new();
    if omitted {
        roles.extend(
            offered
                .iter()
                .find(|role| {
                    role.is_system && role.code.as_deref() == Some(bilibi_authz::STAFF_ROLE)
                })
                .cloned(),
        );
    }
    for (key, values) in [("roles", codes), ("role_ids", ids)] {
        for (at, value) in values.iter().enumerate() {
            let field = format!("{key}[{at}]");
            let role = offered.iter().find(|role| {
                if key == "roles" {
                    value
                        .as_str()
                        .map(str::trim)
                        .is_some_and(|code| role.code.as_deref() == Some(code))
                } else {
                    value.as_i64() == Some(role.id)
                }
            });
            let Some(role) = role else {
                return Err(bilibi_agent_api::invalid(
                    &field,
                    "is not a role you can give; list them with base.authz_agent.role.list",
                ));
            };
            if roles.iter().any(|held| held.id == role.id) {
                return Err(bilibi_agent_api::invalid(&field, "is listed twice"));
            }
            roles.push(role.clone());
        }
    }
    let mut requested_companies = Vec::new();
    if !input["company_id"].is_null() {
        let Some(id) = input["company_id"].as_i64().filter(|id| *id > 0) else {
            return Err(bilibi_agent_api::invalid(
                "company_id",
                "must be a positive id",
            ));
        };
        requested_companies.push(id);
    }
    if !input["company_ids"].is_null() {
        let Some(values) = input["company_ids"].as_array() else {
            return Err(bilibi_agent_api::invalid(
                "company_ids",
                "must be a list of positive ids",
            ));
        };
        for (at, value) in values.iter().enumerate() {
            let Some(id) = value.as_i64().filter(|id| *id > 0) else {
                return Err(bilibi_agent_api::invalid(
                    &format!("company_ids[{at}]"),
                    "must be a positive id",
                ));
            };
            if !requested_companies.contains(&id) {
                requested_companies.push(id);
            }
        }
    }
    let companies =
        crate::invitation_company::resolve_companies(client, scope, &requested_companies)
            .await
            .map_err(refusal)?;
    Ok((
        InvitationInput {
            name: bilibi_agent_api::text_field(input, "name"),
            email: bilibi_agent_api::text_field(input, "email"),
            roles: roles.iter().map(|role| role.id).collect(),
            companies,
        },
        roles,
    ))
}

fn invitation_id(input: &Value) -> bilibi_agent_api::Result<i64> {
    input["invitation_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("invitation_id", "must be a positive id"))
}

enum Write {
    Create,
    Revoke,
    Resend,
}

/// What one invitation write will do, read without writing.
async fn review(
    write: &Write,
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let users = users()?;
    match write {
        Write::Create => {
            let (invitation, roles) = invitation(client, scope, input).await?;
            let replaces = users
                .check_member_invitation(client, scope, &invitation)
                .await
                .map_err(refusal)?;
            let mut step_up = Vec::new();
            if !roles.is_empty() {
                step_up.push(STEP_UP_ROLE);
            }
            if roles.iter().any(|role| role.grant_all) {
                step_up.push(STEP_UP_GRANT_ALL);
            }
            let names = roles
                .iter()
                .map(|role| role.name.as_str())
                .collect::<Vec<_>>();
            let summary = if names.is_empty() {
                format!(
                    "Invite {} ({}) with no roles",
                    invitation.name.trim(),
                    invitation.email.trim()
                )
            } else {
                format!(
                    "Invite {} ({}) with {}",
                    invitation.name.trim(),
                    invitation.email.trim(),
                    names.join(", ")
                )
            };
            // Only facts the person needs to weigh: the roles by name, and a
            // full-access role or a replaced invitation only when there is one.
            let mut facts = json!({
                "summary": summary,
                "name": invitation.name.trim(),
                "email": invitation.email.trim(),
                "roles": names,
                "step_up": step_up,
            });
            if roles.iter().any(|role| role.grant_all) {
                facts["full_access"] = json!(true);
            }
            if replaces {
                facts["replaces_open_invitation"] = json!(true);
            }
            if !invitation.companies.is_empty() {
                let company_names = crate::invitation_company::company_names(
                    client,
                    scope.tenant(),
                    &invitation.companies,
                )
                .await?;
                if let Some(first) = company_names.first() {
                    facts["company"] = json!(first);
                }
                if company_names.len() > 1 {
                    facts["companies"] = json!(company_names);
                }
            }
            Ok(facts)
        }
        Write::Revoke => {
            let id = invitation_id(input)?;
            let open = users
                .open_member_invitation(client, scope, id)
                .await?
                .ok_or_else(|| {
                    bilibi_agent_api::invalid("invitation_id", "is not an open invitation")
                })?;
            Ok(json!({
                "summary": format!("Withdraw the invitation to {} ({})", open.name, open.email),
                "invitation_id": open.id, "user_id": open.user, "name": open.name, "email": open.email,
            }))
        }
        Write::Resend => {
            refuse_impersonating_invite(scope).map_err(refusal)?;
            let id = invitation_id(input)?;
            let open = users
                .open_member_invitation(client, scope, id)
                .await?
                .ok_or_else(|| {
                    bilibi_agent_api::invalid("invitation_id", "is not an open invitation")
                })?;
            Ok(json!({
                "summary": format!("Send the invitation to {} ({}) again with a new link", open.name, open.email),
                "invitation_id": open.id, "user_id": open.user, "name": open.name, "email": open.email,
                "note": "The earlier link stops working.",
            }))
        }
    }
}

impl WriteHandler for Write {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Create).then_some(bilibi_agent_api::CreatedRecord {
            kind: "invitation",
            id_pointer: "/invitation_id",
        })
    }
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::record(
            "/users/{id}",
            "/user_id",
        ))
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The door's own transaction when it gives one, else its unit's
            // connection (ADR 38).
            let facts = match client.transaction() {
                Some(tx) => review(self, tx, scope, input).await?,
                None => review(self, client.sql_client().await?, scope, input).await?,
            };
            if matches!(self, Self::Create) {
                let email = validate_email(&bilibi_agent_api::text_field(input, "email"))
                    .map_err(|error| refusal(InvitationError::Validation(vec![error])))?;
                if !client.reserve_preview_value("core.user.invitation.email", &email) {
                    return Err(bilibi_agent_api::invalid(
                        "email",
                        "is already invited by an earlier step of this plan",
                    ));
                }
            }
            if matches!(self, Self::Resend) {
                let id = invitation_id(input)?;
                if !client.reserve_preview_value("core.user.invitation.resend", &id.to_string()) {
                    return Err(bilibi_agent_api::invalid(
                        "invitation_id",
                        "is sent again by an earlier step of this plan",
                    ));
                }
            }
            Ok(facts.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The review again on this transaction: what the person approved
            // still holds at commit, not only when they looked.
            let mut facts = review(self, tx.sql(), scope, input).await?;
            let users = users()?;
            match self {
                Self::Create => {
                    let sent = users
                        .invite_member_in(tx, scope, &invitation(tx.sql(), scope, input).await?.0)
                        .await
                        .map_err(refusal)?;
                    facts["invitation_id"] = json!(sent.id);
                    facts["user_id"] = json!(sent.user);
                    facts["path"] = json!(format!("/users/{}", sent.user));
                }
                Self::Revoke => users
                    .revoke_member_invitation_in(tx, scope, invitation_id(input)?)
                    .await
                    .map_err(refusal)?,
                Self::Resend => users
                    .resend_member_invitation_in(tx, scope, invitation_id(input)?)
                    .await
                    .map_err(refusal)?,
            }
            Ok(facts.into())
        })
    }
}

struct List;
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn call<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let users = users()?;
            let client = _client.sql_client().await?;
            let open = users.open_member_invitations(client, scope).await?;
            Ok(Output::Data(Data::Json(json!({
                "invitations": open.iter().map(|open| json!({
                    "invitation_id": open.id, "user_id": open.user, "name": open.name,
                    "email": open.email, "sent_at": open.sent_at, "expires_at": open.expires_at,
                    "expired": open.expired, "company_id": open.company, "company_ids": open.companies,
                    "delivery": open.delivery.as_str(), "delivery_at": open.delivery_at,
                })).collect::<Vec<_>>(),
            }))))
        })
    }
}

fn create_schema() -> Value {
    json!({"type":"object","required":["name","email"],"properties":{
        "name":{"type":"string","maxLength":255,"description":"The person's display name."},
        "email":{"type":"string","format":"email","maxLength":254,"description":"Where the invitation goes. An open invitation to the same address is replaced."},
        "roles":{"type":"array","items":{"type":"string","maxLength":255},"description":"Codes of the roles to give, such as staff and sales; the access starts when the invitation is accepted. Find them with base.authz_agent.role.list. You can only give a role whose every capability you hold. Leave both roles and role_ids out to give Staff (personal work and shared records) when you may give it, as Invite user starts with; for business duties, give the closest job role alongside Staff (copying it only for narrower access); pass an empty list to send without a role."},
        "role_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"IDs of roles to give, including custom roles without codes. Find them with base.authz_agent.role.list. Select each role once across roles and role_ids."},
        "company_id":{"type":"integer","minimum":1,"nullable":true,"description":"The operating company the new member works in. Leave both company_id and company_ids blank to use the sole eligible operating company or your current eligible operating company. The desk is created when they accept."},
        "company_ids":{"type":"array","items":{"type":"integer","minimum":1},"description":"Operating companies to assign desks in on acceptance (useful in multi-company workspaces)."}
    }})
}
fn revoke_schema() -> Value {
    json!({"type":"object","required":["invitation_id"],"properties":{"invitation_id":{"type":"integer","minimum":1,"description":"From core.user.invitation.list or the create's result."}}})
}
fn resend_schema() -> Value {
    json!({"type":"object","required":["invitation_id"],"properties":{"invitation_id":{"type":"integer","minimum":1,"description":"From core.user.invitation.list. It keeps the account, roles and desks; the earlier link stops working."}}})
}
fn empty_schema() -> Value {
    json!({"type":"object","properties":{}})
}
fn write_output() -> Value {
    json!({"type":"object","description":"The invitation, its roles and the step-up keys it asks for; after commit also invitation_id, user_id and path."})
}
fn list_output() -> Value {
    json!({"type":"object","description":"invitations: each open invitation, newest first, with invitation_id, user_id, name, email, sent_at, expires_at (UTC), expired, company_id (primary company, or null), company_ids, delivery (pending, sent or failed) and delivery_at."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "core/user.invitations", Provenance { module: "core/user", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "core.user.invitation.list", title: "List open invitations", summary: "Invitations to join this workspace that are not yet accepted or withdrawn, with the address and when each expires.", keywords: &["invitation", "invite", "member", "pending", "user"], capability: LIST, input: empty_schema, output: list_output, handler: Handler::Read(&List), channels: Channels::Every, step_up: &[] },
        Operation { key: CREATE, title: "Invite a member", summary: "Email a person an invitation to join this workspace, with roles that start when they accept. Several invitations fit in one plan. Step-up: base.authz.principal_role.set when it preassigns roles, and base.authz.grant_all_role.assign for a full-access role.", keywords: &["invite", "invitation", "member", "user", "staff", "add", "onboard", "team", "add a user", "give a colleague a login", "new staff account"], capability: INVITE, input: create_schema, output: write_output, handler: Handler::SafeWrite(&Write::Create), channels: Channels::Every, step_up: &[STEP_UP_ROLE, STEP_UP_GRANT_ALL] },
        Operation { key: REVOKE, title: "Withdraw an invitation", summary: "Withdraw an open invitation so its link stops working, and remove the account it was holding.", keywords: &["invitation", "revoke", "withdraw", "cancel", "member"], capability: INVITE, input: revoke_schema, output: write_output, handler: Handler::SafeWrite(&Write::Revoke), channels: Channels::Every, step_up: &[] },
        Operation { key: RESEND, title: "Send an invitation again", summary: "Email an open invitation again with a new link, keeping its account, roles and desks. The earlier link stops working; the delivery outcome is recorded on the invitation.", keywords: &["invitation", "resend", "again", "email", "failed", "pending", "member"], capability: INVITE, input: resend_schema, output: write_output, handler: Handler::SafeWrite(&Write::Resend), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "core.user.invitation", title: "Inviting members", summary: "How to invite people to this workspace and give them roles.", keywords: &["invite", "invitation", "member", "user", "role", "onboard"], capability: INVITE,
        body: "Invite each person with one core.user.invitation.create step (name, email and optional roles); put several steps in one plan or one review_entries call so the person approves them together. Use roles for codes or role_ids for IDs (base.authz_agent.role.list lists them); to make a new role first, use base.authz_agent.role.create in an earlier plan. You can only preassign a role whose every capability you hold, and a full-access role only with full access yourself. Preassigning roles is a two-factor (step-up) operation: a commit may answer step_up_required; ask the person for the current code from their authenticator app and commit the same plan again with step_up_code, which covers every invitation in that plan. Each person gets an email with a link that expires after the workspace's invitation period; inviting the same address again replaces the open invitation. Keep one step per address in a plan: the review refuses a step whose address an earlier step of the same plan already invites (field email), so remove the repeat before asking the person to approve. core.user.invitation.list shows open invitations with their delivery (pending, sent or failed); core.user.invitation.resend sends one again with a new link, keeping its roles and desks (the earlier link stops working), and core.user.invitation.revoke withdraws one. Invitations are never sent while viewing as someone else. Pass company_id to seat them at that company when they accept. If you leave it blank, the sole eligible company or your current eligible company is used. If there are several and you have no eligible current company, choose one." }],
}) }
