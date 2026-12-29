//! Company parent chains, with a locked cycle check.
use crate::{organisation, policy, CompanyService, FieldError};
use bilibi_database::Db;
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use serde::Serialize;
use tokio_postgres::GenericClient;

#[derive(Clone, Debug, Serialize)]
pub struct HierarchyNode {
    pub id: i64,
    pub name: String,
    pub status: String,
    /// Ancestors count from the root (level 1), even when the limit cuts the chain; the requested company is level 1 for descendants.
    pub level: i32,
    /// The node's parent, so a caller can draw the tree: for a descendant,
    /// the requested company or another descendant; for an ancestor, the next
    /// ancestor up, `None` at the root, or a company outside the list when
    /// the limit cut the chain (`truncated`).
    pub parent_id: Option<i64>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Hierarchy {
    pub ancestors: Vec<HierarchyNode>,
    pub descendants: Vec<HierarchyNode>,
    pub truncated: bool,
}
impl CompanyService {
    pub async fn hierarchy(&self, db: &Db, scope: &Scope, id: i64) -> Result<Hierarchy> {
        let client = db.get().await?;
        hierarchy(&**client, scope, id).await
    }
}
pub async fn lock(client: &impl GenericClient, scope: &Scope) -> Result<()> {
    client
        .query_one(
            "SELECT id FROM tenants WHERE id=$1 FOR NO KEY UPDATE",
            &[&scope.tenant()],
        )
        .await?;
    Ok(())
}
const PARENT_LINKS: &str = "core.company.parent";
const NEW_CHILDREN: &str = "core.company.new-child";

#[derive(Default)]
pub(super) struct ParentChanges {
    moves: std::collections::BTreeMap<i64, Option<i64>>,
    new_child_parents: Vec<i64>,
}

impl ParentChanges {
    pub(super) fn preview(client: &dyn bilibi_agent_api::OperationClient) -> Self {
        Self {
            moves: client
                .preview_links(PARENT_LINKS, 0)
                .into_keys()
                .map(|id| {
                    (
                        id,
                        client.preview_links(PARENT_LINKS, id).into_keys().next(),
                    )
                })
                .collect(),
            new_child_parents: client.preview_links(NEW_CHILDREN, 0).into_keys().collect(),
        }
    }

    pub(super) fn record_move(
        client: &dyn bilibi_agent_api::OperationClient,
        id: i64,
        parent: Option<i64>,
    ) {
        client.set_preview_link(PARENT_LINKS, 0, id, true);
        if let Some(parent) = parent {
            client.set_preview_link(PARENT_LINKS, id, parent, true);
        }
    }

    pub(super) fn record_create(client: &dyn bilibi_agent_api::OperationClient, parent: i64) {
        client.set_preview_link(NEW_CHILDREN, 0, parent, true);
    }
}

pub(super) async fn check_parent(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    id: Option<i64>,
    parent: Option<i64>,
    changes: &ParentChanges,
) -> Result<Vec<FieldError>> {
    let Some(parent) = parent else {
        return Ok(Vec::new());
    };
    let limit = policy::depth(client, scope).await?;
    let (moved_ids, new_parents): (Vec<_>, Vec<_>) = changes
        .moves
        .iter()
        .map(|(&id, &parent)| (id, parent))
        .unzip();
    // Keep each recursive lookup tied to its current node. Without OFFSET 0
    // PostgreSQL can flatten the lateral joins and scan every live company
    // at each level, even with the preview edges inlined.
    let row = client.query_opt(
        "WITH RECURSIVE edges AS NOT MATERIALIZED (
            SELECT id,parent_id FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND NOT id=ANY($4)
            UNION ALL SELECT * FROM unnest($4::bigint[], $5::bigint[])
        ), ancestors(origin,id,parent_id,path) AS (
            SELECT id,id,parent_id,ARRAY[id] FROM edges WHERE id IN ($2,$3)
            UNION ALL SELECT a.origin,c.id,c.parent_id,a.path||c.id FROM ancestors a
              CROSS JOIN LATERAL (SELECT * FROM edges WHERE id=a.parent_id OFFSET 0) c
              WHERE NOT c.id=ANY(a.path)
        ), subtree(id,path) AS (
            SELECT id,ARRAY[id] FROM edges WHERE id=$3
            UNION ALL SELECT c.id,s.path||c.id FROM subtree s
              CROSS JOIN LATERAL (SELECT * FROM edges WHERE parent_id=s.id OFFSET 0) c
              WHERE NOT c.id=ANY(s.path)
        )
        SELECT
            COALESCE(bool_or(id=$3) FILTER (WHERE origin=$2),false),
            COALESCE(max(cardinality(path)) FILTER (WHERE origin=$2),0),
            COALESCE(max(cardinality(path)) FILTER (WHERE origin=$3),1)-1,
            COALESCE((SELECT max(cardinality(path) + (id=ANY($6))::int) FROM subtree),1)
        FROM ancestors",
        &[&scope.tenant(), &parent, &id, &moved_ids, &new_parents, &changes.new_child_parents],
    ).await?.ok_or(bilibi_database::Error::Internal)?;
    if row.get::<_, bool>(0) {
        return Ok(vec![FieldError::new(
            "parent_id",
            "Parent company cannot be one of its own subsidiaries.",
        )]);
    }
    let parent_depth: i32 = row.get(1);
    let old_depth: i32 = row.get(2);
    let height: i32 = row.get(3);
    if parent_depth + height > limit && parent_depth > old_depth {
        return Ok(vec![FieldError::new(
            "parent_id",
            format!("Parent company would make the company tree deeper than {limit} levels."),
        )]);
    }
    Ok(Vec::new())
}

pub async fn hierarchy(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: i64,
) -> Result<Hierarchy> {
    crate::setup::refuse(scope)?;
    bilibi_authz::authorize_key(client, scope, crate::VIEW).await?;
    organisation::require_live(client, scope, id).await?;
    let max_depth = policy::depth(client, scope).await?;
    // Company view is tenant-wide, matching the existing detail read.
    let rows = client.query("WITH RECURSIVE up AS (SELECT id,parent_id,name,status,1 AS level,ARRAY[id] AS path FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL UNION ALL SELECT c.id,c.parent_id,c.name,c.status,u.level+1,u.path||c.id FROM up u JOIN companies c ON c.id=u.parent_id AND c.tenant_id=$1 AND c.deleted_at IS NULL WHERE NOT c.id=ANY(u.path)), down AS (SELECT id,parent_id,name,status,1 AS level,ARRAY[id] AS path FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL UNION ALL SELECT c.id,c.parent_id,c.name,c.status,d.level+1,d.path||c.id FROM down d JOIN companies c ON c.parent_id=d.id AND c.tenant_id=$1 AND c.deleted_at IS NULL WHERE d.level<=$3 AND NOT c.id=ANY(d.path)) SELECT id,name,status,level,parent_id,-1 AS direction,EXISTS(SELECT 1 FROM companies c WHERE c.tenant_id=$1 AND c.deleted_at IS NULL AND c.id=u.parent_id) AS more FROM up u WHERE level>1 UNION ALL SELECT id,name,status,level,parent_id,1,EXISTS(SELECT 1 FROM companies c WHERE c.tenant_id=$1 AND c.deleted_at IS NULL AND c.parent_id=d.id AND NOT c.id=ANY(d.path)) FROM down d WHERE level>1 LIMIT 1001", &[&scope.tenant(), &id, &max_depth]).await?;
    let mut result = Hierarchy {
        ancestors: Vec::new(),
        descendants: Vec::new(),
        truncated: rows.len() > 1000,
    };
    let depth_to_root = rows
        .iter()
        .filter(|row| row.get::<_, i32>("direction") < 0)
        .map(|row| row.get::<_, i32>("level"))
        .max()
        .unwrap_or(1);
    for row in rows.iter().take(1000) {
        let level: i32 = row.get("level");
        if level > max_depth {
            result.truncated = true;
            continue;
        }
        if level == max_depth && row.get::<_, bool>("more") {
            result.truncated = true;
        }
        let node = HierarchyNode {
            id: row.get("id"),
            name: row.get("name"),
            status: row.get("status"),
            level,
            parent_id: row.get("parent_id"),
        };
        if row.get::<_, i32>("direction") < 0 {
            result.ancestors.push(node);
        } else {
            result.descendants.push(node);
        }
    }
    for node in &mut result.ancestors {
        node.level = depth_to_root - node.level + 1;
    }
    result.ancestors.sort_by_key(|node| node.level);
    result.descendants.sort_by_key(|n| (n.level, n.id));
    Ok(result)
}
