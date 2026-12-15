//! Starting values into tenants, by code: a missing code is inserted, an
//! existing one is left exactly as the operator keeps it (renamed, moved,
//! retired). The declared default becomes the default only when it is
//! inserted and the list has none. Each list is reconciled under its list
//! lock and within the 500-value cap. Tenant provisioning calls [`provision`] and records the
//! returned changes on its own transaction; the production seed runs
//! [`Seeds`] over every tenant. Nothing runs on boot.
use crate::{
    declaration::{PickList, Reach, Start, LISTS, VALUES_MAX},
    values::{change, lock_list, PickValue, COLUMNS},
};
use bilibi_audit::{record_action, Attribution};
use bilibi_database::{seeds::SeedFuture, Change, Error, Result};
use bilibi_module_registry::{Contribution, RegistryError};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tokio_postgres::GenericClient;

/// The linked declarations; an unmounted module declares none.
pub(crate) fn declared() -> Result<Vec<&'static PickList>> {
    inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == LISTS)
        .map(|entry| Ok(entry.get::<PickList>()?))
        .collect()
}

/// Inserts each missing starting code of every list into `tenant` and
/// returns one `Change` per inserted value, for the caller to record.
async fn reconcile_tenant(
    client: &impl GenericClient,
    tenant: i64,
    lists: &[&'static PickList],
    existing_tenant: bool,
) -> Result<Vec<Change>> {
    let operator = client
        .query_opt(
            "SELECT 1 FROM platform_operator WHERE singleton AND tenant_id=$1",
            &[&tenant],
        )
        .await?
        .is_some();
    let mut changes = Vec::new();
    for list in lists {
        if list.reach == Reach::Installation && !operator {
            continue;
        }
        lock_list(client, tenant, list.key).await?;
        let present: BTreeSet<String> = client
            .query(
                "SELECT code FROM base_picklist_values WHERE tenant_id=$1 AND list=$2",
                &[&tenant, &list.key],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let missing: Vec<&Start> = list
            .values
            .iter()
            .filter(|value| !present.contains(value.code))
            .collect();
        check_capacity(tenant, list, present.len(), &missing, existing_tenant)?;
        let mut count = present.len();
        for (index, value) in list.values.iter().enumerate() {
            if present.contains(value.code) {
                continue;
            }
            if count >= VALUES_MAX {
                continue;
            }
            let position = (index as i32 + 1) * 10;
            let default = list.default == Some(value.code);
            let parents: Vec<&str> = value.parents.to_vec();
            let row = client
                .query_one(
                    &format!("INSERT INTO base_picklist_values(tenant_id,list,code,label,hint,position,is_default,parent_codes) \
                     SELECT $1,$2,$3,$4,$5,$6,$7 AND NOT EXISTS(SELECT 1 FROM base_picklist_values WHERE tenant_id=$1 AND list=$2 AND is_default),$8 \
                     RETURNING {COLUMNS}"),
                    &[&tenant, &list.key, &value.code, &value.label, &value.hint, &position, &default, &parents],
                )
                .await?;
            // An empty `old` records a create.
            changes.push(change(json!({}), &PickValue::from_row(&row, Some(list))?));
            count += 1;
        }
    }
    Ok(changes)
}

fn check_capacity(
    tenant: i64,
    list: &PickList,
    count: usize,
    missing: &[&Start],
    existing_tenant: bool,
) -> Result<()> {
    let mut required = Vec::new();
    for value in missing {
        if existing_tenant && count == VALUES_MAX && value.skip_if_full_on_reconcile {
            bilibi_module_registry::server_log!(Warning, "A full pick-list could not add a starting value." => "pick-list {} in tenant {tenant} is full; starting value {} was not added", list.key, value.code);
        } else {
            required.push(value.code);
        }
    }
    if count + required.len() > VALUES_MAX {
        return Err(Error::Registry(RegistryError::Contribution(format!(
            "pick-list {} in tenant {tenant} already holds {count} values (retired values count, and values are never deleted), so its new starting values {} cannot fit within the {VALUES_MAX}-value limit. Nothing was changed. The release that declares them must not add starting values to a full list: drop these codes from the declaration or reuse existing codes, then run seed-production again.",
            list.key, required.join(", ")
        ))));
    }
    Ok(())
}

async fn reconcile_locked(
    client: &impl GenericClient,
    tenant: i64,
    list: &PickList,
) -> Result<Vec<Change>> {
    lock_list(client, tenant, list.key).await?;
    let present: BTreeSet<String> = client
        .query(
            "SELECT code FROM base_picklist_values WHERE tenant_id=$1 AND list=$2",
            &[&tenant, &list.key],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let missing: Vec<&Start> = list
        .values
        .iter()
        .filter(|value| value.locked && !present.contains(value.code))
        .collect();
    check_capacity(tenant, list, present.len(), &missing, true)?;
    let mut count = present.len();
    let mut changes = Vec::new();
    for (index, value) in list
        .values
        .iter()
        .enumerate()
        .filter(|(_, value)| value.locked)
    {
        let existing = client
            .query_opt(
                &format!("SELECT {COLUMNS} FROM base_picklist_values WHERE tenant_id=$1 AND list=$2 AND code=$3 FOR UPDATE"),
                &[&tenant, &list.key, &value.code],
            )
            .await?;
        if let Some(row) = existing {
            let before = PickValue::from_row(&row, Some(list))?;
            if before.retired() {
                let row = client.query_one(
                    &format!("UPDATE base_picklist_values SET retired_on=NULL, version=version+1 WHERE tenant_id=$1 AND list=$2 AND code=$3 RETURNING {COLUMNS}"),
                    &[&tenant, &list.key, &value.code],
                ).await?;
                changes.push(change(
                    before.to_json(),
                    &PickValue::from_row(&row, Some(list))?,
                ));
            }
        } else if count < VALUES_MAX {
            let position = (index as i32 + 1) * 10;
            let default = list.default == Some(value.code);
            let parents: Vec<&str> = value.parents.to_vec();
            let row = client.query_one(
                &format!("INSERT INTO base_picklist_values(tenant_id,list,code,label,hint,position,is_default,parent_codes) SELECT $1,$2,$3,$4,$5,$6,$7 AND NOT EXISTS(SELECT 1 FROM base_picklist_values WHERE tenant_id=$1 AND list=$2 AND is_default),$8 RETURNING {COLUMNS}"),
                &[&tenant, &list.key, &value.code, &value.label, &value.hint, &position, &default, &parents],
            ).await?;
            changes.push(change(json!({}), &PickValue::from_row(&row, Some(list))?));
            count += 1;
        }
    }
    Ok(changes)
}

/// Moves a tenant's existing `code` after every other value of its list.
async fn reconcile_last(
    client: &impl GenericClient,
    tenant: i64,
    list: &PickList,
    code: &str,
) -> Result<Vec<Change>> {
    lock_list(client, tenant, list.key).await?;
    let Some(row) = client
        .query_opt(
            &format!("SELECT {COLUMNS} FROM base_picklist_values WHERE tenant_id=$1 AND list=$2 AND code=$3 AND position <= (SELECT max(position) FROM base_picklist_values WHERE tenant_id=$1 AND list=$2 AND code<>$3) FOR UPDATE"),
            &[&tenant, &list.key, &code],
        )
        .await?
    else {
        return Ok(Vec::new());
    };
    let before = PickValue::from_row(&row, Some(list))?;
    let row = client
        .query_one(
            &format!("UPDATE base_picklist_values SET position=(SELECT max(position)+10 FROM base_picklist_values WHERE tenant_id=$1 AND list=$2),version=version+1,updated_at=now() WHERE tenant_id=$1 AND list=$2 AND code=$3 RETURNING {COLUMNS}"),
            &[&tenant, &list.key, &code],
        )
        .await?;
    Ok(vec![change(
        before.to_json(),
        &PickValue::from_row(&row, Some(list))?,
    )])
}

/// Gives a tenant the starting values of every linked list, on the
/// provisioning transaction, and returns one `Change` per inserted value: an
/// audited caller records each on its `MutationTransaction`. Installation-wide
/// lists go to the platform operator only, so call it after the operator is
/// marked.
pub async fn provision(client: &impl GenericClient, tenant: i64) -> Result<Vec<Change>> {
    reconcile_tenant(client, tenant, &declared()?, false).await
}

/// [`provision`] for a deployment command that runs without a
/// `MutationTransaction` (the `core/company` provisioning helpers): every
/// inserted value is listed in one retained system action, as the seed does.
pub async fn provision_deployment(client: &impl GenericClient, tenant: i64) -> Result<usize> {
    let changes = provision(client, tenant).await?;
    record(client, tenant, "provision", &changes).await?;
    Ok(changes.len())
}

/// One retained system action naming each reconciled value.
async fn record(
    client: &impl GenericClient,
    tenant: i64,
    principal: &str,
    changes: &[Change],
) -> Result<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut who = Attribution::system(Some(principal))?;
    who.tenant = Some(tenant);
    let values: Vec<Value> = changes
        .iter()
        .map(|change| json!({"id": change.id, "list": change.new["list"], "code": change.new["code"]}))
        .collect();
    record_action(
        client,
        &who,
        None,
        "picklists.starting_values.reconciled",
        json!({"summary":format!("Reconciled {} pick-list value(s)", values.len()),"values":values}),
        true,
    )
    .await?;
    Ok(())
}

/// The service `base/picklists.seeds`, over every live tenant: `reconcile`,
/// `reconcile-locked:<list key>` or `reconcile-last:<list key>:<code>`. A
/// module that adds lists or values after an installation seeded contributes
/// its own seed version naming one of these.
pub(crate) struct Seeds;

enum Operation<'a> {
    All,
    Locked(&'static PickList),
    Last(&'static PickList, &'a str),
}

impl<'a> Operation<'a> {
    fn parse(operation: &'a str, lists: &[&'static PickList]) -> Result<Self> {
        let tenant_list = |key: &str| {
            lists
                .iter()
                .copied()
                .find(|list| list.key == key && list.reach == Reach::Tenant)
                .ok_or(Error::Invalid)
        };
        if operation == "reconcile" {
            Ok(Self::All)
        } else if let Some(key) = operation.strip_prefix("reconcile-locked:") {
            Ok(Self::Locked(tenant_list(key)?))
        } else {
            let (key, code) = operation
                .strip_prefix("reconcile-last:")
                .and_then(|rest| rest.split_once(':'))
                .ok_or(Error::Invalid)?;
            let list = tenant_list(key)?;
            if !list.values.iter().any(|value| value.code == code) {
                return Err(Error::Invalid);
            }
            Ok(Self::Last(list, code))
        }
    }
}

impl bilibi_database::seeds::SeedExecutor for Seeds {
    fn execute<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        operation: &'a str,
    ) -> SeedFuture<'a> {
        Box::pin(async move {
            let lists = declared()?;
            let operation = Operation::parse(operation, &lists)?;
            for row in tx
                .query(
                    "SELECT id FROM tenants WHERE deleted_at IS NULL ORDER BY id",
                    &[],
                )
                .await?
            {
                let tenant = row.get(0);
                let changes = match operation {
                    Operation::All => reconcile_tenant(tx, tenant, &lists, true).await?,
                    Operation::Locked(list) => reconcile_locked(tx, tenant, list).await?,
                    Operation::Last(list, code) => reconcile_last(tx, tenant, list, code).await?,
                };
                record(tx, tenant, "picklists-reconcile", &changes).await?;
            }
            Ok(())
        })
    }
}
