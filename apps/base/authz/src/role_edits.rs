//! Changes to a custom role after it is created: its label and description,
//! the set of capabilities it grants, and deleting it while nobody holds it.
//! System roles are refused: reconciliation owns them. The code stays as
//! created, because tenant policy settings name roles by code.
use super::{lock_tenant_grants, Grants};
use crate::{
    authorize_key, roles,
    roles::{RoleErrors, DELETE, UPDATE},
    step_up, Reach,
};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::GenericClient;

/// What replacing a custom role's capabilities with a new set changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CapabilityChanges {
    /// Keys the role gains, each granted on all records.
    pub added: Vec<String>,
    /// Keys the role loses.
    pub removed: Vec<String>,
}
impl CapabilityChanges {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// The stored role an edit acts on, refused as missing when another tenant
/// owns it and as forbidden when it is a system role.
async fn custom_role(
    client: &impl GenericClient,
    actor: &Scope,
    role: i64,
) -> Result<(String, String)> {
    let row = client
        .query_opt(
            "SELECT is_system,name,description FROM roles WHERE tenant_id=$1 AND id=$2",
            &[&actor.tenant(), &role],
        )
        .await?
        .ok_or(Error::NotFound)?;
    if row.get::<_, bool>(0) {
        return Err(Error::Forbidden);
    }
    Ok((row.get(1), row.get(2)))
}

impl Grants {
    /// Whether [`Grants::update_role_in`] would accept `name` and
    /// `description` (`None` keeps the stored one) for `role`, read without
    /// writing: the same field errors
    /// (blank or long label, long description, a label another role uses).
    pub async fn check_role_update(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        role: i64,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<RoleErrors> {
        self.verify_actor(client, actor).await?;
        authorize_key(client, actor, UPDATE).await?;
        let (current_name, current_description) = custom_role(client, actor, role).await?;
        let name = name.unwrap_or(&current_name);
        let description = description.unwrap_or(&current_description);
        let mut errors = roles::validate_edit(name, description);
        if errors.is_empty()
            && client
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM roles WHERE tenant_id=$1 AND name=$2 AND id<>$3)",
                    &[&actor.tenant(), &name, &role],
                )
                .await?
                .get::<_, bool>(0)
        {
            errors.name.push("has already been taken".into());
        }
        Ok(errors)
    }

    /// Rename a custom role or change its description (`None` keeps the
    /// stored one, read under the row lock), inside the caller's audited
    /// transaction. Field errors write nothing; the caller commits.
    pub async fn update_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        role: i64,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<RoleErrors> {
        // The create lock: a label checked free stays free until the write.
        lock_tenant_grants(tx, actor.tenant()).await?;
        let errors = self
            .check_role_update(tx.sql(), actor, role, name, description)
            .await?;
        if !errors.is_empty() {
            return Ok(errors);
        }
        let tenant = actor.tenant();
        let (name, description) = (name.map(str::to_owned), description.map(str::to_owned));
        tx.mutate(|sql| Box::pin(async move {
            let old = sql.query_one("SELECT name,description FROM roles WHERE tenant_id=$1 AND id=$2 AND NOT is_system FOR UPDATE", &[&tenant, &role]).await?;
            let (old_name, old_description): (String, String) = (old.get(0), old.get(1));
            let name = name.unwrap_or_else(|| old_name.clone());
            let description = description.unwrap_or_else(|| old_description.clone());
            if old_name == name && old_description == description {
                return Ok(((), Vec::new()));
            }
            sql.execute("UPDATE roles SET name=$3,description=$4 WHERE tenant_id=$1 AND id=$2", &[&tenant, &role, &name, &description]).await?;
            Ok(((), vec![Change { kind: "authz.role".into(), id: role, old: json!({"name": old_name, "description": old_description}), new: json!({"name": name, "description": description}) }]))
        })).await?;
        Ok(RoleErrors::default())
    }

    /// What replacing `role`'s capabilities with `keys` would change, read
    /// without writing, with the checks the write makes: each added key is a
    /// staff key the actor (and an impersonating operator) holds on all
    /// records, and fits the role's company-scoped assignments. Removing a key
    /// needs no more than the role permission.
    pub async fn check_role_capabilities(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        role: i64,
        keys: &[String],
    ) -> Result<CapabilityChanges> {
        self.verify_actor(client, actor).await?;
        authorize_key(client, actor, UPDATE).await?;
        custom_role(client, actor, role).await?;
        let tenant = actor.tenant();
        let held: BTreeSet<String> = client
            .query(
                "SELECT capability FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2",
                &[&tenant, &role],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let wanted: BTreeSet<String> = keys.iter().cloned().collect();
        let changes = CapabilityChanges {
            added: wanted.difference(&held).cloned().collect(),
            removed: held.difference(&wanted).cloned().collect(),
        };
        let company_scoped = !changes.added.is_empty()
            && client
                .query_opt(
                    "SELECT role_id FROM principal_roles WHERE tenant_id=$1 AND role_id=$2 AND company_id IS NOT NULL LIMIT 1",
                    &[&tenant, &role],
                )
                .await?
                .is_some();
        for key in &changes.added {
            self.known(key)?;
            self.staff_key(key, false)?;
            if company_scoped
                && !self
                    .vocabulary
                    .capabilities
                    .get(key.as_str())
                    .is_some_and(|c| c.definition.company_scoped)
            {
                return Err(Error::Invalid);
            }
            Self::verify_role_capability_reach(client, actor, key, Reach::All).await?;
        }
        Ok(changes)
    }

    /// Replace a custom role's capabilities with `keys` in the caller's
    /// audited transaction: added keys reach all records, kept keys keep
    /// their reach. One step-up check covers the whole change, as on create;
    /// an unchanged set writes nothing and asks for none.
    pub async fn set_role_capabilities_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        role: i64,
        keys: &[String],
    ) -> Result<CapabilityChanges> {
        lock_tenant_grants(tx, actor.tenant()).await?;
        let changes = self
            .check_role_capabilities(tx.sql(), actor, role, keys)
            .await?;
        if changes.is_empty() {
            return Ok(changes);
        }
        self.step_up
            .require(
                actor,
                step_up::ROLE_CAPABILITY,
                &format!("role:{role} capabilities"),
            )
            .await?;
        let tenant = actor.tenant();
        let (role_name, _) = custom_role(tx.sql(), actor, role).await?;
        let edits = changes
            .added
            .iter()
            .map(|key| (key.clone(), true))
            .chain(changes.removed.iter().map(|key| (key.clone(), false)))
            .collect::<BTreeMap<_, _>>();
        for (key, granted) in edits {
            let role_name = role_name.clone();
            tx.mutate(|sql| Box::pin(async move {
                let old: Option<String> = sql.query_opt("SELECT reach FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 AND capability=$3", &[&tenant, &role, &key]).await?.map(|row| row.get(0));
                let reach = granted.then(|| Reach::All.code());
                if granted {
                    sql.execute("INSERT INTO role_capabilities(tenant_id,role_id,capability,reach) VALUES($1,$2,$3,$4) ON CONFLICT(tenant_id,role_id,capability) DO NOTHING", &[&tenant, &role, &key, &Reach::All.code()]).await?;
                } else {
                    sql.execute("DELETE FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 AND capability=$3", &[&tenant, &role, &key]).await?;
                }
                Ok(((), vec![Change { kind: "authz.role_capability".into(), id: role, old: json!({"role_name": role_name, "capability": key, "granted": old.is_some(), "reach": old}), new: json!({"role_name": role_name, "capability": key, "granted": granted, "reach": reach}) }]))
            })).await?;
        }
        Ok(changes)
    }

    /// Whether [`Grants::delete_role_in`] would delete `role`, read without
    /// writing: a custom role that no account, team or sign-in provider gives
    /// anyone and no shared list view, shared report or report subscription
    /// names. A role in use is refused with the step that frees it.
    pub async fn check_role_delete(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        role: i64,
    ) -> Result<()> {
        self.verify_actor(client, actor).await?;
        authorize_key(client, actor, DELETE).await?;
        custom_role(client, actor, role).await?;
        if roles::held(client, actor, role).await? {
            return Err(Error::Refused(
                "Someone still holds this role. Remove the role from every user and team first."
                    .into(),
            ));
        }
        if let Some(message) = roles::shared_use(client, actor, role).await? {
            return Err(Error::Refused(message.into()));
        }
        Ok(())
    }

    /// Delete a custom role nobody holds, in the caller's audited
    /// transaction, with its capabilities and the field restrictions that
    /// name it. Shares of lists and reports with the role go with it. No
    /// account loses access, so no step-up is asked.
    pub async fn delete_role_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        role: i64,
    ) -> Result<()> {
        // The assignment lock: nobody is given the role while it is deleted.
        lock_tenant_grants(tx, actor.tenant()).await?;
        self.check_role_delete(tx.sql(), actor, role).await?;
        let tenant = actor.tenant();
        tx.mutate(|sql| Box::pin(async move {
            let row = sql.query_one("SELECT company_id,name,code,description FROM roles WHERE tenant_id=$1 AND id=$2 AND NOT is_system FOR UPDATE", &[&tenant, &role]).await?;
            let role_name: String = row.get(1);
            let mut changes = Vec::new();
            for row in sql.query("DELETE FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 RETURNING capability,reach", &[&tenant, &role]).await? {
                let (key, reach): (String, String) = (row.get(0), row.get(1));
                changes.push(Change { kind: "authz.role_capability".into(), id: role, old: json!({"role_name": role_name, "capability": key, "granted": true, "reach": reach}), new: json!({"role_name": role_name, "capability": key, "granted": false, "reach": null}) });
            }
            for row in sql.query("DELETE FROM field_restrictions WHERE tenant_id=$1 AND role_id=$2 RETURNING table_id,field_id", &[&tenant, &role]).await? {
                let (table, field): (String, String) = (row.get(0), row.get(1));
                changes.push(Change { kind: "authz.field_restriction".into(), id: role, old: json!({"role_name": role_name, "table_id": table, "field_id": field, "restricted": true}), new: json!({"role_name": role_name, "table_id": table, "field_id": field, "restricted": false}) });
            }
            sql.execute("DELETE FROM roles WHERE tenant_id=$1 AND id=$2", &[&tenant, &role]).await?;
            changes.push(Change { kind: "authz.role".into(), id: role, old: json!({"company_id": row.get::<_, Option<i64>>(0), "name": role_name, "code": row.get::<_, Option<String>>(2), "description": row.get::<_, String>(3), "is_system": false, "grant_all": false}), new: json!({}) });
            Ok(((), changes))
        })).await
    }
}
