//! Tenant definitions share the value facade with mounted declarations.
use crate::{
    declaration::{code_candidates, code_from, code_shaped},
    values::{home, lock_list},
    Checked, FieldError, PickList, PickLists, Reach, CODE_MAX, MANAGE, VIEW,
};
use bilibi_authz::authorize_key;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::{ReadClient, Scope};
use serde::Serialize;
use serde_json::json;
use tokio_postgres::{GenericClient, Row};

const PREFIX: &str = "tenant.";
const LABEL_RULE: &str = "Enter a name of 1 to 120 characters.";

fn label_shaped(label: &str) -> bool {
    !label.is_empty() && label.chars().count() <= 120 && !label.chars().any(char::is_control)
}

#[derive(Clone, Debug, Serialize)]
pub struct ListInfo {
    pub key: String,
    pub label: String,
    pub parent: Option<String>,
    #[serde(skip)]
    pub reach: Reach,
    #[serde(skip)]
    pub capability: Option<&'static str>,
    #[serde(skip)]
    pub(crate) declaration: Option<&'static PickList>,
}

impl From<&'static PickList> for ListInfo {
    fn from(list: &'static PickList) -> Self {
        Self {
            key: list.key.into(),
            label: list.label.into(),
            parent: list.parent.map(str::to_owned),
            reach: list.reach,
            capability: list.capability,
            declaration: Some(list),
        }
    }
}

impl ListInfo {
    fn tenant(row: Row) -> Self {
        Self {
            key: row.get("key"),
            label: row.get("label"),
            parent: row.get("parent"),
            reach: Reach::Tenant,
            capability: None,
            declaration: None,
        }
    }

    /// The lists whose codes can be exposed on an ordinary record.
    pub fn usable_in_custom_fields(&self) -> bool {
        self.reach == Reach::Tenant
            && self.capability.is_none()
            && (self.declaration.is_none() || self.parent.is_none())
    }
}

impl PickLists {
    /// Resolves a list in the caller's tenant, including mounted declarations.
    pub async fn resolve(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        key: &str,
    ) -> Result<ListInfo> {
        if let Ok(list) = self.list(key) {
            return Ok(list.into());
        }
        if !key.starts_with(PREFIX) {
            return Err(Error::NotFound);
        }
        client
            .query_opt(
                "SELECT key,label,parent FROM base_picklist_lists WHERE tenant_id=$1 AND key=$2",
                &[&scope.tenant(), &key],
            )
            .await?
            .map(ListInfo::tenant)
            .ok_or(Error::NotFound)
    }

    pub(crate) async fn available(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Vec<ListInfo>> {
        let mut lists: Vec<_> = self.lists().map(ListInfo::from).collect();
        lists.extend(client.query(
            "SELECT key,label,parent FROM base_picklist_lists WHERE tenant_id=$1 ORDER BY key",
            &[&scope.tenant()],
        ).await?.into_iter().map(ListInfo::tenant));
        Ok(lists)
    }

    pub(crate) async fn value_counts(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        lists: &[ListInfo],
    ) -> Result<std::collections::BTreeMap<String, (i64, i64)>> {
        let mut counts = std::collections::BTreeMap::new();
        for reach in [Reach::Tenant, Reach::Installation] {
            let keys: Vec<String> = lists
                .iter()
                .filter(|list| list.reach == reach)
                .map(|list| list.key.clone())
                .collect();
            let Some(list) = lists.iter().find(|list| list.reach == reach) else {
                continue;
            };
            let Some(tenant) = home(client, scope, list).await? else {
                continue;
            };
            counts.extend(client.query(
                "SELECT list, count(*) FILTER (WHERE retired_on IS NULL), count(*) FILTER (WHERE retired_on IS NOT NULL)
                 FROM base_picklist_values WHERE tenant_id=$1 AND list=ANY($2) GROUP BY list",
                &[&tenant, &keys],
            ).await?.into_iter().map(|row| (row.get::<_, String>(0), (row.get::<_, i64>(1), row.get::<_, i64>(2)))));
        }
        Ok(counts)
    }

    /// Lists that can be used as sources of custom-field values.
    pub async fn custom_field_lists(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Vec<ListInfo>> {
        Ok(self
            .available(client, scope)
            .await?
            .into_iter()
            .filter(ListInfo::usable_in_custom_fields)
            .collect())
    }

    pub(crate) async fn check_list(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
        label: &str,
        parent: Option<&str>,
        write: bool,
    ) -> Result<Checked<ListInfo>> {
        authorize_key(client, scope, VIEW).await?;
        authorize_key(client, scope, MANAGE).await?;
        let key = key.trim().to_ascii_lowercase();
        let label = label.trim();
        let parent = parent.map(str::trim).filter(|parent| !parent.is_empty());
        let mut errors = Vec::new();
        // No key given: make one from the name, as a person would.
        let derived = key.is_empty();
        let mut suffix = if derived {
            code_from(label, CODE_MAX).replace('.', "_")
        } else {
            key.strip_prefix(PREFIX).unwrap_or(&key).to_owned()
        };
        if derived && suffix.is_empty() {
            suffix = "list".into();
        }
        if !code_shaped(&suffix, CODE_MAX) || suffix.contains('.') {
            errors.push(FieldError::new(
                "list",
                "Use up to 64 letters, digits, underscores or hyphens.",
            ));
        }
        if !label_shaped(label) {
            errors.push(FieldError::new("label", LABEL_RULE));
        }
        if write && errors.is_empty() {
            // One lock for every new list of the tenant: two creates cannot
            // both take one key, given or made from the name.
            lock_list(client, scope.tenant(), PREFIX).await?;
        }
        let mut key = format!("{PREFIX}{suffix}");
        if errors.is_empty() {
            let taken: std::collections::BTreeSet<String> = client
                .query(
                    "SELECT key FROM base_picklist_lists WHERE tenant_id=$1",
                    &[&scope.tenant()],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            if derived {
                key = code_candidates(&suffix, CODE_MAX)
                    .map(|candidate| format!("{PREFIX}{candidate}"))
                    .find(|candidate| !taken.contains(candidate))
                    .ok_or(Error::Internal)?;
            } else if taken.contains(&key) {
                errors.push(FieldError::new("list", "This list key is already in use."));
            }
        }
        if let Some(parent) = parent {
            match self.resolve(client, scope, parent).await {
                Ok(list) if list.usable_in_custom_fields() => {}
                Ok(_) | Err(Error::NotFound) => errors.push(FieldError::new(
                    "parent",
                    "Choose a pick-list available to custom fields.",
                )),
                Err(error) => return Err(error),
            }
        }
        // The parent already exists and list definitions never change their
        // parent, so a new list cannot introduce a cycle.
        Ok(if errors.is_empty() {
            Ok(ListInfo {
                key,
                label: label.into(),
                parent: parent.map(str::to_owned),
                reach: Reach::Tenant,
                capability: None,
                declaration: None,
            })
        } else {
            Err(errors)
        })
    }

    pub(crate) async fn create_list(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        label: &str,
        parent: Option<&str>,
    ) -> Result<Checked<ListInfo>> {
        let list = match self
            .check_list(tx.sql(), scope, key, label, parent, true)
            .await?
        {
            Ok(list) => list,
            Err(errors) => return Ok(Err(errors)),
        };
        let tenant = scope.tenant();
        tx.mutate(move |sql| Box::pin(async move {
            let id = sql.query_one(
                "INSERT INTO base_picklist_lists(tenant_id,key,label,parent) VALUES($1,$2,$3,$4) RETURNING id",
                &[&tenant, &list.key, &list.label, &list.parent],
            ).await?.get(0);
            let change = Change { kind: "picklist".into(), id, old: json!({}), new: json!(list) };
            Ok((Ok(list), vec![change]))
        })).await
    }

    /// A tenant-created list under its new name, with the name it had. A
    /// mounted list keeps the name its module declares.
    pub(crate) async fn check_rename_list(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        key: &str,
        label: &str,
        write: bool,
    ) -> Result<Checked<(ListInfo, ListInfo)>> {
        authorize_key(client, scope, VIEW).await?;
        authorize_key(client, scope, MANAGE).await?;
        let lock = if write { " FOR UPDATE" } else { "" };
        let before = client
            .query_opt(
                &format!("SELECT key,label,parent FROM base_picklist_lists WHERE tenant_id=$1 AND key=$2{lock}"),
                &[&scope.tenant(), &key],
            )
            .await?
            .map(ListInfo::tenant);
        let Some(before) = before else {
            return match self.list(key) {
                Ok(_) => Ok(Err(vec![FieldError::new(
                    "list",
                    "This list comes with the software and keeps its name.",
                )])),
                Err(_) => Err(Error::NotFound),
            };
        };
        let label = label.trim();
        if !label_shaped(label) {
            return Ok(Err(vec![FieldError::new("label", LABEL_RULE)]));
        }
        let after = ListInfo {
            label: label.into(),
            ..before.clone()
        };
        Ok(Ok((before, after)))
    }

    pub(crate) async fn rename_list(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        label: &str,
    ) -> Result<Checked<ListInfo>> {
        let (before, after) = match self
            .check_rename_list(tx.sql(), scope, key, label, true)
            .await?
        {
            Ok(pair) => pair,
            Err(errors) => return Ok(Err(errors)),
        };
        if before.label == after.label {
            return Ok(Ok(after));
        }
        let tenant = scope.tenant();
        tx.mutate(move |sql| Box::pin(async move {
            let id = sql.query_one(
                "UPDATE base_picklist_lists SET label=$3 WHERE tenant_id=$1 AND key=$2 RETURNING id",
                &[&tenant, &after.key, &after.label],
            ).await?.get(0);
            let change = Change { kind: "picklist".into(), id, old: json!(before), new: json!(after) };
            Ok((Ok(after), vec![change]))
        })).await
    }
}
