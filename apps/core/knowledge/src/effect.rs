//! What saving or deleting a category does to who reads its articles.
use crate::readers::{self, CategoryReaders};
use bilibi_database::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tokio_postgres::GenericClient;

/// Articles a category change opens to more people, or takes off customer Help.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadersEffect {
    pub opened_to_all_staff: i64,
    /// Still limited, to readers some of whom could not read them before.
    pub opened_to_more_staff: i64,
    pub opened_to_customers: i64,
    pub hidden_from_customers: i64,
}

/// The change a category is about to get.
pub(crate) enum Next<'a> {
    Saved {
        parent: Option<i64>,
        readers: Option<&'a CategoryReaders>,
    },
    /// Its articles move to `articles`, the categories below it to `below`.
    Deleted {
        articles: Option<i64>,
        below: Option<i64>,
    },
}

/// The companies (`false`) and roles (`true`) of one limit.
type Limit = HashSet<(bool, i64)>;

fn limit_of(readers: &CategoryReaders) -> Limit {
    let companies = readers.companies.iter().map(|c| (false, c.id));
    companies
        .chain(readers.roles.iter().map(|r| (true, r.id)))
        .collect()
}

#[derive(Clone)]
struct Tree {
    parents: HashMap<i64, Option<i64>>,
    limits: HashMap<i64, Limit>,
}

impl Tree {
    /// The limits that hold in `category`: its own and every one above it.
    fn limits(&self, category: Option<i64>) -> Vec<&Limit> {
        let mut found = Vec::new();
        let mut at = category;
        // The tree holds no loop; the count only bounds the walk.
        for _ in 0..=self.parents.len() {
            let Some(id) = at else { break };
            found.extend(self.limits.get(&id));
            at = self.parents.get(&id).copied().flatten();
        }
        found
    }

    fn below(&self, category: i64) -> Vec<i64> {
        let mut found = vec![category];
        let mut next = 0;
        while let Some(&parent) = found.get(next) {
            let children = self.parents.iter().filter(|(_, p)| **p == Some(parent));
            let new: Vec<i64> = children
                .map(|(id, _)| *id)
                .filter(|id| !found.contains(id))
                .collect();
            found.extend(new);
            next += 1;
        }
        found
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shift {
    /// Nobody gains, and customers lose nothing.
    Kept,
    AllStaff,
    MoreStaff,
    Limited,
}

/// A reader must match one entry of every limit. Nobody gains when each old
/// limit still holds, as it was or narrower.
fn shift(before: &[&Limit], after: &[&Limit]) -> Shift {
    match (before.is_empty(), after.is_empty()) {
        (true, true) => Shift::Kept,
        (true, false) => Shift::Limited,
        (false, true) => Shift::AllStaff,
        (false, false) => {
            let holds = |old: &&Limit| after.iter().any(|new| new.is_subset(old));
            if before.iter().all(holds) {
                Shift::Kept
            } else {
                Shift::MoreStaff
            }
        }
    }
}

pub(crate) async fn effect_on(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    category: i64,
    next: Next<'_>,
) -> Result<ReadersEffect> {
    let parents = client
        .query(
            "SELECT id, parent_id FROM core_knowledge_categories WHERE tenant_id=$1",
            &[&tenant],
        )
        .await?;
    let before = Tree {
        parents: parents.iter().map(|r| (r.get(0), r.get(1))).collect(),
        limits: readers::readers_on(client, tenant)
            .await?
            .iter()
            .map(|(id, readers)| (*id, limit_of(readers)))
            .collect(),
    };
    let mut after = before.clone();
    let moved = match next {
        Next::Saved { parent, readers } => {
            after.parents.insert(category, parent);
            match readers {
                Some(readers) => after.limits.insert(category, limit_of(readers)),
                None => after.limits.remove(&category),
            };
            Some(category)
        }
        Next::Deleted { articles, below } => {
            for parent in after.parents.values_mut() {
                if *parent == Some(category) {
                    *parent = below;
                }
            }
            articles
        }
    };
    let (mut all, mut more, mut limited) = (Vec::new(), Vec::new(), Vec::new());
    for id in before.below(category) {
        let now = if id == category { moved } else { Some(id) };
        match shift(&before.limits(Some(id)), &after.limits(now)) {
            Shift::Kept => {}
            Shift::AllStaff => all.push(id),
            Shift::MoreStaff => more.push(id),
            Shift::Limited => limited.push(id),
        }
    }
    if all.is_empty() && more.is_empty() && limited.is_empty() {
        return Ok(ReadersEffect::default());
    }
    let row = client
        .query_one(
            "WITH shown AS (\
                SELECT a.id, r.category_id, \
                    r.id=a.published_revision_id AND r.status='published' \
                      AND r.audience='external' \
                      AND (r.expires_at IS NULL OR r.expires_at > now()) AS live \
                FROM core_knowledge_articles a \
                JOIN core_knowledge_revisions r ON r.tenant_id=a.tenant_id \
                 AND r.id IN (a.published_revision_id, a.active_revision_id) \
                 AND r.deleted_at IS NULL \
                WHERE a.tenant_id=$1 AND a.deleted_at IS NULL\
             ) \
             SELECT COUNT(DISTINCT id) FILTER (WHERE category_id = ANY($2)), \
                COUNT(DISTINCT id) FILTER (WHERE category_id = ANY($3)), \
                COUNT(*) FILTER (WHERE live AND category_id = ANY($2)), \
                COUNT(*) FILTER (WHERE live AND category_id = ANY($4)) \
             FROM shown",
            &[&tenant, &all, &more, &limited],
        )
        .await?;
    Ok(ReadersEffect {
        opened_to_all_staff: row.get(0),
        opened_to_more_staff: row.get(1),
        opened_to_customers: row.get(2),
        hidden_from_customers: row.get(3),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HR: (bool, i64) = (true, 1);
    const SALES: (bool, i64) = (true, 2);
    /// Same number as the HR role, but a company.
    const NORTH: (bool, i64) = (false, 1);

    fn limit(of: &[(bool, i64)]) -> Limit {
        of.iter().copied().collect()
    }

    #[test]
    fn counts_everyone_who_gains() {
        let (hr, both) = (limit(&[HR]), limit(&[HR, SALES]));
        let (north, nobody) = (limit(&[NORTH]), limit(&[]));
        assert_eq!(shift(&[&hr], &[]), Shift::AllStaff);
        assert_eq!(shift(&[&hr], &[&both]), Shift::MoreStaff);
        assert_eq!(shift(&[&hr], &[&north]), Shift::MoreStaff);
        assert_eq!(shift(&[&nobody], &[&hr]), Shift::MoreStaff);
        // A narrower category leaves while the wider limit above stays.
        assert_eq!(shift(&[&hr, &both], &[&both]), Shift::MoreStaff);
    }

    #[test]
    fn narrowing_opens_nothing() {
        let (hr, both, nobody) = (limit(&[HR]), limit(&[HR, SALES]), limit(&[]));
        assert_eq!(shift(&[], &[]), Shift::Kept);
        assert_eq!(shift(&[], &[&hr]), Shift::Limited);
        assert_eq!(shift(&[&both], &[&hr]), Shift::Kept);
        assert_eq!(shift(&[&both], &[&both, &hr]), Shift::Kept);
        assert_eq!(shift(&[&both, &hr], &[&hr]), Shift::Kept);
        assert_eq!(shift(&[&hr], &[&nobody]), Shift::Kept);
    }

    #[test]
    fn a_limit_covers_what_is_below_it() {
        let tree = Tree {
            parents: HashMap::from([(1, None), (2, Some(1)), (3, Some(2)), (4, None)]),
            limits: HashMap::from([(1, limit(&[HR])), (3, limit(&[SALES]))]),
        };
        assert_eq!(tree.limits(Some(3)).len(), 2);
        assert_eq!(tree.limits(Some(2)), vec![&limit(&[HR])]);
        assert!(tree.limits(Some(4)).is_empty() && tree.limits(None).is_empty());
        assert_eq!(tree.below(1), vec![1, 2, 3]);
    }
}
