//! Hierarchical article categories (`core_knowledge_categories`) with cycle
//! detection, sibling ordering, and audience-filtered counts. Who may read one
//! is in `readers`.
use crate::{
    readers::{self, CategoryReaders, ReadersChange},
    store, Knowledge, CATEGORY_RECORD, MANAGE, VIEW,
};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, ops::Deref};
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
    pub readers: ReadersChange,
}

/// A category as its managers see it, also one whose articles they may not read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedCategory {
    #[serde(flatten)]
    pub category: Category,
    /// Who it is limited to; `None` is all staff. A category above may limit
    /// it further.
    pub readers: Option<CategoryReaders>,
    /// Whether the manager asking may read its articles.
    pub readable: bool,
}

impl Deref for ManagedCategory {
    type Target = Category;
    fn deref(&self) -> &Category {
        &self.category
    }
}

/// A saved category and what saving it did to who reads its articles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCategory {
    #[serde(flatten)]
    pub managed: ManagedCategory,
    #[serde(flatten)]
    pub effect: ReadersEffect,
}

impl Deref for SavedCategory {
    type Target = Category;
    fn deref(&self) -> &Category {
        &self.managed.category
    }
}

/// Articles a category change opens to all staff and to customers, or takes off
/// customer Help.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadersEffect {
    pub opened_to_all_staff: i64,
    pub opened_to_customers: i64,
    pub hidden_from_customers: i64,
}

/// What a category change does, given whether the category was and will be
/// under a limit, its own or one above it.
async fn effect_on(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    category: i64,
    (was, will): (bool, bool),
) -> Result<ReadersEffect> {
    if was == will {
        return Ok(ReadersEffect::default());
    }
    // A category below with its own limit keeps it, so the change stops there.
    let row = client
        .query_one(
            "WITH RECURSIVE changed(id) AS (\
                SELECT $2::bigint UNION \
                SELECT c.id FROM core_knowledge_categories c JOIN changed p ON c.parent_id=p.id \
                WHERE c.tenant_id=$1 AND NOT c.limited\
             ) \
             SELECT COUNT(DISTINCT a.id)::bigint, \
                COUNT(*) FILTER (WHERE r.id=a.published_revision_id AND r.status='published' \
                    AND r.audience='external' AND (r.expires_at IS NULL OR r.expires_at > now()))::bigint \
             FROM core_knowledge_articles a \
             JOIN core_knowledge_revisions r ON r.tenant_id=a.tenant_id \
              AND r.id IN (a.published_revision_id, a.active_revision_id) AND r.deleted_at IS NULL \
             WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
               AND r.category_id IN (SELECT id FROM changed)",
            &[&tenant, &category],
        )
        .await?;
    Ok(if was {
        ReadersEffect {
            opened_to_all_staff: row.get(0),
            opened_to_customers: row.get(1),
            ..ReadersEffect::default()
        }
    } else {
        ReadersEffect {
            hidden_from_customers: row.get(1),
            ..ReadersEffect::default()
        }
    })
}

/// A checked category save: the limit it will have and what that changes.
struct CheckedSave {
    name: String,
    before: Option<CategoryReaders>,
    readers: Option<CategoryReaders>,
    effect: ReadersEffect,
}

/// A category about to be deleted, and where its articles go.
pub(crate) struct Deletion {
    pub name: String,
    pub parent_id: Option<i64>,
    /// The category above, when a limit holds there: the articles move up to
    /// it instead of opening to everyone as uncategorised.
    pub moves_to: Option<i64>,
    pub moves_to_name: Option<String>,
    pub effect: ReadersEffect,
}

impl Deletion {
    /// What happens to the articles, for the confirmation.
    pub fn consequence(&self) -> String {
        if let Some(parent) = &self.moves_to_name {
            return format!("Articles in this category move to “{parent}”.");
        }
        let stay = "Articles in this category stay and become uncategorised.";
        let mut text = match self.effect.opened_to_all_staff {
            0 => return stay.into(),
            1 => format!("{stay} All staff can then read 1 article that is limited now."),
            n => format!("{stay} All staff can then read {n} articles that are limited now."),
        };
        match self.effect.opened_to_customers {
            0 => {}
            all if all == self.effect.opened_to_all_staff => text.push_str(" So can customers."),
            some => text.push_str(&format!(" Customers can read {some} of them too.")),
        }
        text
    }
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
    let closed = readers::closed_for(client, scope, audience).await?;
    let all = list_on(client, scope.tenant(), audience, &closed).await?;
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

/// Every category with its limit, for the people who manage them.
pub(crate) async fn managed_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<ManagedCategory>> {
    let closed = readers::closed(client, scope).await?;
    let mut limits = readers::readers_on(client, scope.tenant()).await?;
    Ok(list_on(client, scope.tenant(), "internal", &[])
        .await?
        .into_iter()
        .map(|category| ManagedCategory {
            readers: limits.remove(&category.id),
            readable: !closed.contains(&category.id),
            category,
        })
        .collect())
}

async fn list_on(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    audience: &str,
    closed: &[i64],
) -> Result<Vec<Category>> {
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
             WHERE c.tenant_id=$1 AND NOT (c.id = ANY($3)) \
             GROUP BY c.id, c.parent_id, c.name, c.position, c.version \
             ORDER BY c.position ASC, lower(c.name) ASC, c.id ASC",
            &[&tenant, &audience, &closed],
        )
        .await?;
    Ok(rows.iter().map(decode_category).collect())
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

    /// Every category and who may read it, for `core.knowledge.manage`.
    pub async fn managed_categories(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<ManagedCategory>> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        managed_on(client, &scope).await
    }

    pub async fn preview_save_category(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &CategoryInput,
    ) -> Result<Value> {
        let checked = self.check_save(client, scope, input).await?;
        Ok(json!({
            "id": input.id,
            "parent_id": input.parent_id,
            "name": checked.name,
            "position": input.position,
            "readers": checked.readers,
            "opened_to_all_staff": checked.effect.opened_to_all_staff,
            "opened_to_customers": checked.effect.opened_to_customers,
            "hidden_from_customers": checked.effect.hidden_from_customers,
        }))
    }

    async fn check_save(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &CategoryInput,
    ) -> Result<CheckedSave> {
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
        let before = match input.id {
            Some(id) => readers::readers_on(client, scope.tenant())
                .await?
                .remove(&id),
            None => None,
        };
        let after = readers::check_change(client, &scope, before.as_ref(), &input.readers).await?;
        let effect = match input.id {
            Some(id) => {
                let limited = readers::limited(client, scope.tenant()).await?;
                let under = input.parent_id.is_some_and(|p| limited.contains(&p));
                let change = (limited.contains(&id), after.is_some() || under);
                effect_on(client, scope.tenant(), id, change).await?
            }
            None => ReadersEffect::default(),
        };
        Ok(CheckedSave {
            name: name.to_owned(),
            before,
            readers: after,
            effect,
        })
    }

    pub async fn save_category(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: &CategoryInput,
    ) -> Result<SavedCategory> {
        if tx.context().tenant != scope.tenant() {
            return Err(Error::Forbidden);
        }
        let scope = self.fresh(tx.sql(), scope, MANAGE).await?;
        store::lock(tx.sql(), &scope).await?;
        let checked = self.check_save(tx.sql(), &scope, input).await?;
        let tenant = scope.tenant();
        let CheckedSave {
            name,
            before,
            readers: after,
            effect,
        } = checked;
        let limit = after.clone();
        let parent_id = input.parent_id;
        let position = input.position;
        let target_id = input.id;
        let expected_ver = input.version;
        let category = tx.mutate(move |sql| {
            Box::pin(async move {
                let who = |readers: &Option<CategoryReaders>| readers::audit(readers.as_ref());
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
                    if before != after {
                        readers::store_in(sql, tenant, id, after.as_ref()).await?;
                    }
                    Ok((
                        saved.clone(),
                        vec![Change {
                            kind: CATEGORY_RECORD.into(),
                            id,
                            old: json!({"name": old_name, "parent_id": old_parent, "position": old_pos, "who_can_read": who(&before), "version": cur_ver}),
                            new: json!({"name": saved.name, "parent_id": saved.parent_id, "position": saved.position, "who_can_read": who(&after), "version": saved.version}),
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
                    if after.is_some() {
                        readers::store_in(sql, tenant, saved.id, after.as_ref()).await?;
                    }
                    Ok((
                        saved.clone(),
                        vec![Change {
                            kind: CATEGORY_RECORD.into(),
                            id: saved.id,
                            old: json!({}),
                            new: json!({"name": saved.name, "parent_id": saved.parent_id, "position": saved.position, "who_can_read": who(&after), "version": saved.version}),
                        }],
                    ))
                }
            })
        })
        .await?;
        let readable = !readers::closed(tx.sql(), &scope)
            .await?
            .contains(&category.id);
        Ok(SavedCategory {
            managed: ManagedCategory {
                category,
                readers: limit,
                readable,
            },
            effect,
        })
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
        self.preview_save_category(
            client,
            &scope,
            &CategoryInput {
                id: Some(id),
                version: Some(version),
                parent_id,
                name,
                position,
                readers: ReadersChange::Keep,
            },
        )
        .await
    }

    pub async fn move_category(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        parent_id: Option<i64>,
        position: i32,
    ) -> Result<SavedCategory> {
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
                readers: ReadersChange::Keep,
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
        let deletion = self.check_deletion(client, scope, id, version).await?;
        Ok(json!({
            "id": id,
            "name": deletion.name,
            "parent_id": deletion.parent_id,
            "articles_move_to": deletion.moves_to,
            "opened_to_all_staff": deletion.effect.opened_to_all_staff,
            "opened_to_customers": deletion.effect.opened_to_customers,
        }))
    }

    pub(crate) async fn check_deletion(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<Deletion> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        let row = client
            .query_opt(
                "SELECT c.name, c.parent_id, c.version, p.name \
                 FROM core_knowledge_categories c \
                 LEFT JOIN core_knowledge_categories p \
                   ON p.tenant_id=c.tenant_id AND p.id=c.parent_id \
                 WHERE c.tenant_id=$1 AND c.id=$2",
                &[&scope.tenant(), &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let current: i64 = row.get(2);
        if current != version {
            return Err(Error::stale(current));
        }
        let parent_id: Option<i64> = row.get(1);
        let limited = readers::limited(client, scope.tenant()).await?;
        let moves_to = parent_id.filter(|parent| limited.contains(parent));
        let change = (limited.contains(&id), moves_to.is_some());
        let effect = effect_on(client, scope.tenant(), id, change).await?;
        Ok(Deletion {
            name: row.get(0),
            parent_id,
            moves_to,
            moves_to_name: moves_to.and_then(|_| row.get(3)),
            effect,
        })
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
        // The tenant lock holds every category still from this check to the end.
        store::lock(tx.sql(), &scope).await?;
        let deletion = self.check_deletion(tx.sql(), &scope, id, version).await?;
        let tenant = scope.tenant();
        let limit = readers::readers_on(tx.sql(), tenant).await?.remove(&id);
        tx.mutate(move |sql| {
            Box::pin(async move {
                let (old_parent, moves_to) = (deletion.parent_id, deletion.moves_to);
                // Re-parent direct children to the deleted category's parent and
                // uncategorise revisions pointing at it so no article data is
                // lost; under a limit above, they move there and stay limited.
                sql.execute(
                    "UPDATE core_knowledge_categories SET parent_id=$3, version=version+1 \
                     WHERE tenant_id=$1 AND parent_id=$2",
                    &[&tenant, &id, &old_parent],
                )
                .await?;
                sql.execute(
                    "UPDATE core_knowledge_revisions SET category_id=$3 \
                     WHERE tenant_id=$1 AND category_id=$2",
                    &[&tenant, &id, &moves_to],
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
                        old: json!({"name": deletion.name, "parent_id": old_parent, "who_can_read": readers::audit(limit.as_ref()), "version": version}),
                        new: json!({}),
                    }],
                ))
            })
        })
        .await
    }
}
