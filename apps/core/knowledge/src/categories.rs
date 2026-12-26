//! Hierarchical article categories (`core_knowledge_categories`) with cycle
//! detection, sibling ordering, and audience-filtered counts.
use crate::{store, Knowledge, CATEGORY_RECORD, MANAGE, VIEW};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio_postgres::{GenericClient, Row};

const MAX_CATEGORY_NAME: usize = 120;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub position: i32,
    pub published_count: i64,
    pub version: i64,
}

#[derive(Clone, Debug, Default)]
pub struct CategoryInput {
    pub id: Option<i64>,
    pub version: Option<i64>,
    pub parent_id: Option<i64>,
    pub name: String,
    pub position: i32,
}

fn decode_category(row: &Row) -> Category {
    Category {
        id: row.get(0),
        parent_id: row.get(1),
        name: row.get(2),
        position: row.get(3),
        published_count: row.get(4),
        version: row.get(5),
    }
}

pub(crate) async fn categories_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    audience: &str,
) -> Result<Vec<Category>> {
    store::validate_audience(audience)?;
    let rows = client
        .query(
            "SELECT c.id, c.parent_id, c.name, c.position, \
                COUNT(a.id)::bigint AS published_count, c.version \
             FROM core_knowledge_categories c \
             LEFT JOIN core_knowledge_revisions r \
               ON r.tenant_id=c.tenant_id AND r.category_id=c.id AND r.deleted_at IS NULL \
              AND r.status='published' AND (r.expires_at IS NULL OR r.expires_at > now()) \
              AND ($2='internal' OR r.audience='external' OR ($2='partner' AND r.audience='partner')) \
             LEFT JOIN core_knowledge_articles a \
               ON a.tenant_id=r.tenant_id AND a.id=r.article_id \
              AND a.published_revision_id=r.id AND a.deleted_at IS NULL \
             WHERE c.tenant_id=$1 \
             GROUP BY c.id, c.parent_id, c.name, c.position, c.version \
             ORDER BY c.position ASC, lower(c.name) ASC, c.id ASC",
            &[&scope.tenant(), &audience],
        )
        .await?;
    let all: Vec<Category> = rows.iter().map(decode_category).collect();
    if audience != "external" {
        return Ok(all);
    }
    // For external queries, keep categories that carry published external
    // articles (or have a descendant that does).
    let mut keep = HashSet::<i64>::new();
    for cat in &all {
        if cat.published_count > 0 {
            let mut cursor = Some(cat.id);
            while let Some(cid) = cursor {
                if !keep.insert(cid) {
                    break;
                }
                cursor = all.iter().find(|c| c.id == cid).and_then(|c| c.parent_id);
            }
        }
    }
    Ok(all.into_iter().filter(|c| keep.contains(&c.id)).collect())
}

async fn check_no_cycle(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    category_id: Option<i64>,
    parent_id: Option<i64>,
) -> Result<()> {
    let Some(mut cursor) = parent_id else {
        return Ok(());
    };
    if cursor <= 0 {
        return Err(Error::refused("Choose an existing parent category."));
    }
    if category_id == Some(cursor) {
        return Err(Error::refused("A category cannot be placed inside itself."));
    }
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(cursor) {
            return Err(Error::refused(
                "That parent creates a loop in the category tree.",
            ));
        }
        let row = client
            .query_opt(
                "SELECT parent_id FROM core_knowledge_categories WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &cursor],
            )
            .await?
            .ok_or_else(|| Error::refused("Parent category could not be found."))?;
        let next: Option<i64> = row.get(0);
        if category_id.is_some() && next == category_id {
            return Err(Error::refused(
                "A category cannot be moved inside one of its own subcategories.",
            ));
        }
        match next {
            Some(p) => cursor = p,
            None => return Ok(()),
        }
    }
}

impl Knowledge {
    pub async fn categories(
        &self,
        db: &mut Db,
        scope: &Scope,
        audience: &str,
    ) -> Result<Vec<Category>> {
        let client = db.get().await?;
        let scope = self.fresh(&**client, scope, VIEW).await?;
        categories_on(&**client, &scope, audience).await
    }

    pub async fn preview_save_category(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &CategoryInput,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let name = input.name.trim();
        if name.is_empty() || name.chars().count() > MAX_CATEGORY_NAME || name.contains('\0') {
            return Err(Error::refused(
                "Give the category a name up to 120 characters.",
            ));
        }
        if let Some(id) = input.id {
            let row = client
                .query_opt(
                    "SELECT version FROM core_knowledge_categories WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &id],
                )
                .await?
                .ok_or(Error::NotFound)?;
            let current: i64 = row.get(0);
            let expected = input
                .version
                .ok_or_else(|| Error::refused("Supply the category version to update it."))?;
            if current != expected {
                return Err(Error::stale(current));
            }
        }
        check_no_cycle(client, scope.tenant(), input.id, input.parent_id).await?;
        Ok(json!({
            "id": input.id,
            "parent_id": input.parent_id,
            "name": name,
            "position": input.position,
        }))
    }

    pub async fn save_category(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &CategoryInput,
    ) -> Result<Category> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, MANAGE).await?;
        store::lock(tx.sql(), &scope).await?;
        let _ = self.preview_save_category(tx.sql(), &scope, input).await?;
        let tenant = scope.tenant();
        let name = input.name.trim().to_owned();
        let parent_id = input.parent_id;
        let position = input.position;
        let target_id = input.id;
        let expected_ver = input.version;
        tx.mutate(move |sql| {
            Box::pin(async move {
                if let Some(id) = target_id {
                    let row = sql
                        .query_opt(
                            "SELECT name, parent_id, position, version \
                             FROM core_knowledge_categories \
                             WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                            &[&tenant, &id],
                        )
                        .await?
                        .ok_or(Error::NotFound)?;
                    let cur_ver: i64 = row.get(3);
                    if Some(cur_ver) != expected_ver {
                        return Err(Error::stale(cur_ver));
                    }
                    let old_name: String = row.get(0);
                    let old_parent: Option<i64> = row.get(1);
                    let old_pos: i32 = row.get(2);
                    let updated = sql
                        .query_one(
                            "UPDATE core_knowledge_categories \
                             SET name=$3, parent_id=$4, position=$5, version=version+1 \
                             WHERE tenant_id=$1 AND id=$2 \
                             RETURNING id, parent_id, name, position, 0::bigint, version",
                            &[&tenant, &id, &name, &parent_id, &position],
                        )
                        .await?;
                    let saved = decode_category(&updated);
                    Ok((
                        saved.clone(),
                        vec![Change {
                            kind: CATEGORY_RECORD.into(),
                            id,
                            old: json!({"name": old_name, "parent_id": old_parent, "position": old_pos, "version": cur_ver}),
                            new: json!({"name": saved.name, "parent_id": saved.parent_id, "position": saved.position, "version": saved.version}),
                        }],
                    ))
                } else {
                    let inserted = sql
                        .query_one(
                            "INSERT INTO core_knowledge_categories(tenant_id, parent_id, name, position) \
                             VALUES ($1, $2, $3, $4) \
                             RETURNING id, parent_id, name, position, 0::bigint, version",
                            &[&tenant, &parent_id, &name, &position],
                        )
                        .await?;
                    let saved = decode_category(&inserted);
                    Ok((
                        saved.clone(),
                        vec![Change {
                            kind: CATEGORY_RECORD.into(),
                            id: saved.id,
                            old: json!({}),
                            new: json!({"name": saved.name, "parent_id": saved.parent_id, "position": saved.position, "version": saved.version}),
                        }],
                    ))
                }
            })
        })
        .await
    }

    pub async fn preview_move_category(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
        parent_id: Option<i64>,
        position: i32,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let row = client
            .query_opt(
                "SELECT name, version FROM core_knowledge_categories WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let name: String = row.get(0);
        let current: i64 = row.get(1);
        if current != version {
            return Err(Error::stale(current));
        }
        check_no_cycle(client, scope.tenant(), Some(id), parent_id).await?;
        Ok(json!({
            "id": id,
            "name": name,
            "parent_id": parent_id,
            "position": position,
        }))
    }

    pub async fn move_category(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        parent_id: Option<i64>,
        position: i32,
    ) -> Result<Category> {
        let scope_fresh = self.fresh(tx.sql(), scope, MANAGE).await?;
        let name: String = tx
            .sql()
            .query_opt(
                "SELECT name FROM core_knowledge_categories WHERE tenant_id=$1 AND id=$2",
                &[&scope_fresh.tenant(), &id],
            )
            .await?
            .map(|r| r.get(0))
            .ok_or(Error::NotFound)?;
        self.save_category(
            tx,
            &scope_fresh,
            &CategoryInput {
                id: Some(id),
                version: Some(version),
                parent_id,
                name,
                position,
            },
        )
        .await
    }

    pub async fn preview_delete_category(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<Value> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let row = client
            .query_opt(
                "SELECT name, parent_id, version FROM core_knowledge_categories WHERE tenant_id=$1 AND id=$2",
                &[&scope.tenant(), &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let current: i64 = row.get(2);
        if current != version {
            return Err(Error::stale(current));
        }
        Ok(json!({
            "id": id,
            "name": row.get::<_, String>(0),
            "parent_id": row.get::<_, Option<i64>>(1),
        }))
    }

    pub async fn delete_category(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<()> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, MANAGE).await?;
        store::lock(tx.sql(), &scope).await?;
        let tenant = scope.tenant();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let row = sql
                    .query_opt(
                        "SELECT name, parent_id, version FROM core_knowledge_categories \
                         WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                        &[&tenant, &id],
                    )
                    .await?
                    .ok_or(Error::NotFound)?;
                let cur_ver: i64 = row.get(2);
                if cur_ver != version {
                    return Err(Error::stale(cur_ver));
                }
                let old_name: String = row.get(0);
                let old_parent: Option<i64> = row.get(1);
                // Re-parent direct children to the deleted category's parent and
                // uncategorise revisions pointing at it so no article data is lost.
                sql.execute(
                    "UPDATE core_knowledge_categories SET parent_id=$3, version=version+1 \
                     WHERE tenant_id=$1 AND parent_id=$2",
                    &[&tenant, &id, &old_parent],
                )
                .await?;
                sql.execute(
                    "UPDATE core_knowledge_revisions SET category_id=NULL \
                     WHERE tenant_id=$1 AND category_id=$2",
                    &[&tenant, &id],
                )
                .await?;
                sql.execute(
                    "DELETE FROM core_knowledge_categories WHERE tenant_id=$1 AND id=$2",
                    &[&tenant, &id],
                )
                .await?;
                Ok((
                    (),
                    vec![Change {
                        kind: CATEGORY_RECORD.into(),
                        id,
                        old: json!({"name": old_name, "parent_id": old_parent, "version": cur_ver}),
                        new: json!({}),
                    }],
                ))
            })
        })
        .await
    }
}
