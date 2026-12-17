//! Database updates for contributed roles and first-owner provisioning.
use super::Grants;
use crate::vocabulary::SystemRole;
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{Db, Result};
use serde_json::json;
use tokio_postgres::Transaction;

impl Grants {
    /// Explicit deployment/CLI operation. It extends the existing seed roles
    /// in place, preserves IDs/assignments/restrictions/direct overrides, and
    /// synchronizes only the contributed roles' metadata and role grants.
    /// Returns how many roles changed, and one line for each role skipped
    /// because another role holds its name or code.
    pub async fn reconcile(&self, db: &mut Db) -> Result<(usize, Vec<String>)> {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        lock_roles(&tx).await?;
        let tenants = tx
            .query(
                "SELECT id FROM tenants WHERE deleted_at IS NULL ORDER BY id",
                &[],
            )
            .await?;
        let mut changed = 0;
        let mut skipped = Vec::new();
        for tenant in tenants {
            let (updated, conflicts) = self.sync_roles(&tx, tenant.get(0)).await?;
            changed += updated;
            skipped.extend(conflicts);
        }
        tx.commit().await?;
        Ok((changed, skipped))
    }

    /// Provision the contributed roles for a tenant before giving its first
    /// owner or administrator a role.
    pub async fn reconcile_tenant_in(&self, tx: &Transaction<'_>, tenant: i64) -> Result<()> {
        lock_roles(tx).await?;
        self.sync_roles(tx, tenant).await?;
        Ok(())
    }

    async fn sync_roles(&self, tx: &Transaction<'_>, tenant: i64) -> Result<(usize, Vec<String>)> {
        let mut changed = 0;
        let mut skipped = Vec::new();
        for role in self.vocabulary.roles.values() {
            let updated = reconcile_role(
                tx,
                tenant,
                role,
                self.vocabulary
                    .engagement_roles
                    .contains(role.definition.code),
            )
            .await?;
            match updated {
                Ok(updated) => changed += usize::from(updated),
                Err(conflict) => skipped.push(conflict),
            }
        }
        Ok((changed, skipped))
    }
}

async fn lock_roles(tx: &Transaction<'_>) -> Result<()> {
    tx.execute("SELECT pg_advisory_xact_lock(841319)", &[])
        .await?;
    // Rows inserted with explicit IDs (older seeds, fixtures) never advance identity.
    tx.batch_execute("LOCK TABLE roles IN SHARE ROW EXCLUSIVE MODE; SELECT setval(pg_get_serial_sequence('roles','id'),GREATEST(COALESCE((SELECT max(id) FROM roles),1),nextval(pg_get_serial_sequence('roles','id'))),true)").await?;
    Ok(())
}

async fn reconcile_role(
    tx: &Transaction<'_>,
    tenant: i64,
    role: &SystemRole,
    requires_engagement: bool,
) -> Result<std::result::Result<bool, String>> {
    let d = role.definition;
    let matching = tx
        .query(
            "SELECT id,code,is_system,to_jsonb(roles) FROM roles
         WHERE tenant_id=$1 AND (code=$2 OR name=$3) FOR UPDATE",
            &[&tenant, &d.code, &d.name],
        )
        .await?;
    // An existing custom role may have the same name or code as a newly
    // installed role. Its assignments never inherit the contributed grants.
    for row in &matching {
        if !row.get::<_, bool>(2) || row.get::<_, Option<&str>>(1) != Some(d.code) {
            return Ok(Err(format!(
                "Skipped built-in role {} ({}) in tenant {tenant}: role {} already uses its name or code.",
                d.name, d.code, row.get::<_, i64>(0),
            )));
        }
    }
    let (id, old, metadata_changed) = match matching.first() {
        Some(row) => {
            let id: i64 = row.get(0);
            let updated = tx.execute(
                "UPDATE roles SET name=$3, grant_all=$4, description=$5, requires_engagement=$6
                 WHERE tenant_id=$1 AND id=$2
                 AND (name,grant_all,description,requires_engagement) IS DISTINCT FROM ($3,$4,$5,$6)",
                &[&tenant, &id, &d.name, &d.grant_all, &d.description, &requires_engagement],
            ).await?;
            (id, row.get::<_, serde_json::Value>(3), updated != 0)
        }
        None => {
            let row = tx.query_one(
                "INSERT INTO roles(tenant_id,name,code,is_system,grant_all,description,requires_engagement)
                 VALUES($1,$2,$3,true,$4,$5,$6) RETURNING id",
                &[&tenant, &d.name, &d.code, &d.grant_all, &d.description, &requires_engagement],
            ).await?;
            (row.get(0), json!({}), true)
        }
    };
    let desired: Vec<&str> = if d.grant_all {
        Vec::new()
    } else {
        role.capabilities.iter().copied().collect()
    };
    let removed = tx.query(
        "DELETE FROM role_capabilities WHERE tenant_id=$1 AND role_id=$2 AND NOT(capability=ANY($3))
         RETURNING capability",
        &[&tenant, &id, &desired],
    ).await?;
    let added = tx
        .query(
            "INSERT INTO role_capabilities(tenant_id,role_id,capability)
         SELECT $1,$2,unnest($3::text[]) ON CONFLICT DO NOTHING RETURNING capability",
            &[&tenant, &id, &desired],
        )
        .await?;
    if !metadata_changed && added.is_empty() && removed.is_empty() {
        return Ok(Ok(false));
    }
    let mut who = Attribution::system(Some("authz-reconcile"))?;
    who.tenant = Some(tenant);
    record_action(
        tx,
        &who,
        None,
        "authz.system_role.reconciled",
        json!({
            "role_id": id,
            "code": d.code,
            "before": old,
            "capabilities": desired,
            "grant_all": d.grant_all,
            "added": added.iter().map(|row| row.get::<_, &str>(0)).collect::<Vec<_>>(),
            "removed": removed.iter().map(|row| row.get::<_, &str>(0)).collect::<Vec<_>>(),
        }),
        true,
    )
    .await?;
    Ok(Ok(true))
}
