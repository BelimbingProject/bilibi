//! What saving or deleting a category does to who reads its articles.
use crate::readers::{self, CategoryReaders};
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use tokio_postgres::GenericClient;

/// How many articles a category change opens to more people or closes to some.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadersEffect {
    /// Articles the person making the change can open now and not after it.
    pub hidden_from_you: i64,
    /// Articles that some staff can open now and not after it.
    pub hidden_from_some_staff: i64,
    pub hidden_from_customers: i64,
    pub opened_to_all_staff: i64,
    /// Still limited, to readers some of whom could not read them before.
    pub opened_to_more_staff: i64,
    pub opened_to_customers: i64,
}

impl ReadersEffect {
    /// What the change will do, one sentence for each group of people.
    pub(crate) fn before_saving(&self) -> Vec<String> {
        self.sentences(false)
    }

    /// What the change did.
    pub(crate) fn after_saving(&self) -> Vec<String> {
        self.sentences(true)
    }

    fn sentences(&self, saved: bool) -> Vec<String> {
        [
            (
                self.hidden_from_you,
                "You will no longer be able to open {}.",
                "You can no longer open {}.",
            ),
            (
                self.hidden_from_some_staff,
                "Fewer staff will be able to open {}.",
                "Fewer staff can now open {}.",
            ),
            (
                self.hidden_from_customers,
                "{} will be hidden from customers.",
                "Customers can no longer read {}.",
            ),
            (
                self.opened_to_all_staff,
                "All staff will be able to open {}.",
                "All staff can now open {}.",
            ),
            (
                self.opened_to_more_staff,
                "More staff will be able to open {}.",
                "More staff can now open {}.",
            ),
            (
                self.opened_to_customers,
                "Customers will be able to read {}.",
                "Customers can now read {}.",
            ),
        ]
        .into_iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, will, now)| {
            let articles = match n {
                1 => "1 article".into(),
                n => format!("{n} articles"),
            };
            (if saved { now } else { will }).replace("{}", &articles)
        })
        .collect()
    }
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
pub(crate) type Limit = HashSet<(bool, i64)>;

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

/// Every reader `after` lets in was let in by `before` too. A reader must match
/// one entry of every limit, so each old limit must still hold, as it was or
/// narrower.
fn nobody_gains(before: &[&Limit], after: &[&Limit]) -> bool {
    before
        .iter()
        .all(|old| after.iter().any(|new| new.is_subset(old)))
}

/// Whether the person with these companies and roles passes every limit.
fn passes(mine: &Limit, limits: &[&Limit]) -> bool {
    limits.iter().all(|limit| !limit.is_disjoint(mine))
}

/// The categories a change opens or closes, by who notices.
#[derive(Default)]
struct Moved {
    all: Vec<i64>,
    more: Vec<i64>,
    fewer: Vec<i64>,
    limited: Vec<i64>,
    lost: Vec<i64>,
}

impl Moved {
    fn note(&mut self, id: i64, before: &[&Limit], after: &[&Limit], mine: &Limit) {
        if !before.is_empty() && after.is_empty() {
            self.all.push(id);
        } else if !nobody_gains(before, after) {
            self.more.push(id);
        }
        if !nobody_gains(after, before) {
            self.fewer.push(id);
        }
        if before.is_empty() && !after.is_empty() {
            self.limited.push(id);
        }
        if passes(mine, before) && !passes(mine, after) {
            self.lost.push(id);
        }
    }
}

/// What the change does, and whether `scope` may read the category after it.
/// `category` is `None` for a new one.
pub(crate) async fn effect_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    category: Option<i64>,
    next: Next<'_>,
) -> Result<(ReadersEffect, bool)> {
    let tenant = scope.tenant();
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
    let mine = readers::companies_and_roles(client, scope).await?;
    // No category has the ID 0, so a new one can use it here.
    let changed = category.unwrap_or(0);
    let mut after = before.clone();
    let moved = match next {
        Next::Saved { parent, readers } => {
            after.parents.insert(changed, parent);
            match readers {
                Some(readers) => after.limits.insert(changed, limit_of(readers)),
                None => after.limits.remove(&changed),
            };
            Some(changed)
        }
        Next::Deleted { articles, below } => {
            for parent in after.parents.values_mut() {
                if *parent == Some(changed) {
                    *parent = below;
                }
            }
            articles
        }
    };
    let readable = passes(&mine, &after.limits(moved));
    if category.is_none() {
        return Ok((ReadersEffect::default(), readable));
    }
    let mut found = Moved::default();
    for id in before.below(changed) {
        let now = if id == changed { moved } else { Some(id) };
        found.note(id, &before.limits(Some(id)), &after.limits(now), &mine);
    }
    if found.all.is_empty() && found.more.is_empty() && found.fewer.is_empty() {
        return Ok((ReadersEffect::default(), readable));
    }
    let row = client
        .query_one(
            "WITH shown AS (\
                SELECT a.id, r.category_id, \
                    r.id=COALESCE(a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) AS decides, \
                    r.id=a.published_revision_id AND r.status='published' \
                      AND r.audience='external' \
                      AND (r.expires_at IS NULL OR r.expires_at > now()) AS live \
                FROM core_knowledge_articles a \
                JOIN core_knowledge_revisions r ON r.tenant_id=a.tenant_id \
                 AND r.id IN (a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
                 AND r.deleted_at IS NULL \
                WHERE a.tenant_id=$1 AND a.deleted_at IS NULL\
             ) \
             SELECT COUNT(DISTINCT id) FILTER (WHERE category_id = ANY($2)), \
                COUNT(DISTINCT id) FILTER (WHERE category_id = ANY($3)), \
                COUNT(*) FILTER (WHERE live AND category_id = ANY($2)), \
                COUNT(*) FILTER (WHERE live AND category_id = ANY($4)), \
                COUNT(*) FILTER (WHERE decides AND category_id = ANY($5)), \
                COUNT(*) FILTER (WHERE decides AND category_id = ANY($6)) \
             FROM shown",
            &[
                &tenant,
                &found.all,
                &found.more,
                &found.limited,
                &found.fewer,
                &found.lost,
            ],
        )
        .await?;
    Ok((
        ReadersEffect {
            opened_to_all_staff: row.get(0),
            opened_to_more_staff: row.get(1),
            opened_to_customers: row.get(2),
            hidden_from_customers: row.get(3),
            hidden_from_some_staff: row.get(4),
            hidden_from_you: row.get(5),
        },
        readable,
    ))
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
    fn sees_everyone_who_gains() {
        let (hr, both) = (limit(&[HR]), limit(&[HR, SALES]));
        let (north, nobody) = (limit(&[NORTH]), limit(&[]));
        assert!(!nobody_gains(&[&hr], &[]));
        assert!(!nobody_gains(&[&hr], &[&both]));
        assert!(!nobody_gains(&[&hr], &[&north]));
        assert!(!nobody_gains(&[&nobody], &[&hr]));
        // A narrower category leaves while the wider limit above stays.
        assert!(!nobody_gains(&[&hr, &both], &[&both]));
    }

    #[test]
    fn narrowing_opens_nothing() {
        let (hr, both, nobody) = (limit(&[HR]), limit(&[HR, SALES]), limit(&[]));
        assert!(nobody_gains(&[], &[]) && nobody_gains(&[], &[&hr]));
        assert!(nobody_gains(&[&both], &[&hr]));
        assert!(nobody_gains(&[&both], &[&both, &hr]));
        assert!(nobody_gains(&[&both, &hr], &[&hr]));
        assert!(nobody_gains(&[&hr], &[&nobody]));
    }

    #[test]
    fn a_reader_needs_one_entry_of_every_limit() {
        let (hr, both, north, nobody) = (
            limit(&[HR]),
            limit(&[HR, SALES]),
            limit(&[NORTH]),
            limit(&[]),
        );
        assert!(passes(&nobody, &[]));
        assert!(passes(&hr, &[&both]));
        assert!(!passes(&hr, &[&both, &north]));
        assert!(!passes(&hr, &[&nobody]));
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
