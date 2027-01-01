//! What saving or deleting a category does to who reads its articles.
use crate::readers::{self, CategoryReaders, Limits};
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tokio_postgres::GenericClient;

/// People a category change shuts out or lets in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum People {
    /// The person making the change.
    You,
    SomeStaff,
    /// The articles stay limited, but some staff who could not read them can.
    MoreStaff,
    AllStaff,
    Customers,
}

/// Articles that the same people lose or gain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedArticles {
    pub count: i64,
    /// The first few by title. None when the person making the change cannot
    /// open the articles now.
    pub titles: Vec<String>,
    pub hidden_from: Vec<People>,
    pub opened_to: Vec<People>,
}

/// What a category change does to who reads its articles. Each article counts
/// in one entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReadersEffect(pub Vec<MovedArticles>);

/// "a", "a and b", "a, b and c".
fn list(parts: &[String]) -> String {
    match parts.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

impl MovedArticles {
    /// The articles by name, or how many there are when this person may not
    /// know their names.
    fn subject(&self, saved: bool) -> String {
        let articles = |n: i64, which: &str| match n {
            1 => format!("1 {which}article"),
            n => format!("{n} {which}articles"),
        };
        if self.titles.is_empty() {
            let when = if saved {
                "could not open"
            } else {
                "cannot open now"
            };
            return format!("{} you {when}", articles(self.count, ""));
        }
        let mut names: Vec<String> = self.titles.iter().map(|t| format!("“{t}”")).collect();
        let more = self.count - i64::try_from(names.len()).unwrap_or(0);
        if more > 0 {
            names.push(articles(more, "more "));
        }
        list(&names)
    }

    fn sentence(&self, saved: bool) -> String {
        let you = self.hidden_from.contains(&People::You);
        let name = |people: &[People]| -> String {
            let names: Vec<String> = people
                .iter()
                .map(|one| {
                    match one {
                        People::You => "you",
                        People::SomeStaff if you => "other staff",
                        People::SomeStaff => "some staff",
                        People::MoreStaff => "more staff",
                        People::AllStaff => "all staff",
                        People::Customers => "customers",
                    }
                    .to_owned()
                })
                .collect();
            list(&names)
        };
        let (hidden, opened) = (name(&self.hidden_from), name(&self.opened_to));
        let verb = match (saved, self.count) {
            (false, _) => "will",
            (true, 1) => "is now",
            (true, _) => "are now",
        };
        let be = if saved { "" } else { "be " };
        let what = match (hidden.is_empty(), opened.is_empty()) {
            (false, false) => format!("{be}hidden from {hidden}, and open to {opened}"),
            (false, true) => format!("{be}hidden from {hidden}"),
            _ => format!("open to {opened}"),
        };
        format!("{} {verb} {what}.", self.subject(saved))
    }
}

impl ReadersEffect {
    /// What the change will do, naming each article once.
    pub(crate) fn before_saving(&self) -> Vec<String> {
        self.0.iter().map(|moved| moved.sentence(false)).collect()
    }

    /// What the change did.
    pub(crate) fn after_saving(&self) -> Vec<String> {
        self.0.iter().map(|moved| moved.sentence(true)).collect()
    }

    pub(crate) fn hides_from_you(&self) -> bool {
        (self.0.iter()).any(|moved| moved.hidden_from.contains(&People::You))
    }
}

/// The companies (`false`) and roles (`true`) of one limit.
pub(crate) type Limit = HashSet<(bool, i64)>;

impl CategoryReaders {
    pub(crate) fn limit(&self) -> Limit {
        let companies = self.companies.iter().map(|c| (false, c.id));
        companies
            .chain(self.roles.iter().map(|r| (true, r.id)))
            .collect()
    }
}

/// The limits that hold in `category`: its own and every one above it.
fn limits_in(limits: &Limits, category: Option<i64>) -> Vec<Limit> {
    limits
        .holding(category)
        .into_iter()
        .map(CategoryReaders::limit)
        .collect()
}

/// Every reader `after` lets in was let in by `before` too. A reader must match
/// one entry of every limit, so each old limit must still hold, as it was or
/// narrower.
fn nobody_gains(before: &[Limit], after: &[Limit]) -> bool {
    before
        .iter()
        .all(|old| after.iter().any(|new| new.is_subset(old)))
}

/// Whether the person with these companies and roles passes every limit.
fn passes(mine: &Limit, limits: &[Limit]) -> bool {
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
    fn note(&mut self, id: i64, before: &[Limit], after: &[Limit], mine: &Limit) {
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

/// What going from the limits `before` to `after` does to the articles in the
/// category `changed` and below it, and whether `scope` may read that category
/// afterwards. Its own articles end up in `moved`. A new category has none.
pub(crate) async fn effect_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    (before, after): (&Limits, &Limits),
    changed: Option<i64>,
    moved: Option<i64>,
) -> Result<(ReadersEffect, bool)> {
    let mine = readers::companies_and_roles(client, scope).await?;
    let readable = passes(&mine, &limits_in(after, moved));
    let Some(changed) = changed else {
        return Ok((ReadersEffect::default(), readable));
    };
    let mut found = Moved::default();
    for id in before.below(changed) {
        let now = if id == changed { moved } else { Some(id) };
        let (old, new) = (limits_in(before, Some(id)), limits_in(after, now));
        found.note(id, &old, &new, &mine);
    }
    if found.all.is_empty() && found.more.is_empty() && found.fewer.is_empty() {
        return Ok((ReadersEffect::default(), readable));
    }
    let closed = readers::closed(client, scope).await?;
    let rows = client
        .query(
            "WITH shown AS (\
                SELECT a.id, r.title, r.category_id, \
                    r.id=COALESCE(a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) AS decides, \
                    r.id=a.published_revision_id AND r.status='published' \
                      AND r.audience='external' \
                      AND (r.expires_at IS NULL OR r.expires_at > now()) AS live \
                FROM core_knowledge_articles a \
                JOIN core_knowledge_revisions r ON r.tenant_id=a.tenant_id \
                 AND r.id IN (a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
                 AND r.deleted_at IS NULL \
                WHERE a.tenant_id=$1 AND a.deleted_at IS NULL\
             ), moved AS (\
                SELECT id, MAX(title) FILTER (WHERE decides AND (category_id = ANY($7)) IS NOT TRUE) AS title, \
                    COALESCE(bool_or(decides AND category_id = ANY($6)), false) AS from_you, \
                    COALESCE(bool_or(decides AND category_id = ANY($5)), false) AS from_staff, \
                    COALESCE(bool_or(live AND category_id = ANY($4)), false) AS from_customers, \
                    COALESCE(bool_or(category_id = ANY($2)), false) AS to_all, \
                    COALESCE(bool_or(category_id = ANY($3)), false) AS to_more, \
                    COALESCE(bool_or(live AND category_id = ANY($2)), false) AS to_customers \
                FROM shown GROUP BY id\
             ) \
             SELECT COUNT(*), \
                COALESCE((array_agg(title ORDER BY lower(title), id) FILTER (WHERE title IS NOT NULL))[1:3], '{}'), \
                from_you, from_staff, from_customers, to_all, to_more AND NOT to_all, to_customers \
             FROM moved \
             WHERE from_you OR from_staff OR from_customers OR to_all OR to_more \
             GROUP BY title IS NULL, from_you, from_staff, from_customers, to_all, to_more, to_customers \
             ORDER BY from_you DESC, from_staff DESC, from_customers DESC, title IS NULL, COUNT(*) DESC",
            &[
                &scope.tenant(),
                &found.all,
                &found.more,
                &found.limited,
                &found.fewer,
                &found.lost,
                &closed,
            ],
        )
        .await?;
    let moved = rows.iter().map(|row| {
        let people = |which: &[(usize, People)]| -> Vec<People> {
            (which.iter().filter(|(at, _)| row.get(*at)))
                .map(|(_, people)| *people)
                .collect()
        };
        MovedArticles {
            count: row.get(0),
            titles: row.get(1),
            hidden_from: people(&[
                (2, People::You),
                (3, People::SomeStaff),
                (4, People::Customers),
            ]),
            opened_to: people(&[
                (5, People::AllStaff),
                (6, People::MoreStaff),
                (7, People::Customers),
            ]),
        }
    });
    Ok((ReadersEffect(moved.collect()), readable))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HR: (bool, i64) = (true, 1);
    const SALES: (bool, i64) = (true, 2);
    /// Same number as the HR role, but a company.
    const NORTH: (bool, i64) = (false, 1);

    const BOTH: &[(bool, i64)] = &[HR, SALES];

    fn limit(of: &[(bool, i64)]) -> Limit {
        of.iter().copied().collect()
    }

    fn all(limits: &[&[(bool, i64)]]) -> Vec<Limit> {
        limits.iter().map(|of| limit(of)).collect()
    }

    fn gains_nobody(before: &[&[(bool, i64)]], after: &[&[(bool, i64)]]) -> bool {
        nobody_gains(&all(before), &all(after))
    }

    #[test]
    fn sees_everyone_who_gains() {
        assert!(!gains_nobody(&[&[HR]], &[]));
        assert!(!gains_nobody(&[&[HR]], &[BOTH]));
        assert!(!gains_nobody(&[&[HR]], &[&[NORTH]]));
        assert!(!gains_nobody(&[&[]], &[&[HR]]));
        // A narrower category leaves while the wider limit above stays.
        assert!(!gains_nobody(&[&[HR], BOTH], &[BOTH]));
    }

    #[test]
    fn narrowing_opens_nothing() {
        assert!(gains_nobody(&[], &[]) && gains_nobody(&[], &[&[HR]]));
        assert!(gains_nobody(&[BOTH], &[&[HR]]));
        assert!(gains_nobody(&[BOTH], &[BOTH, &[HR]]));
        assert!(gains_nobody(&[BOTH, &[HR]], &[&[HR]]));
        assert!(gains_nobody(&[&[HR]], &[&[]]));
    }

    #[test]
    fn a_reader_needs_one_entry_of_every_limit() {
        let hr = limit(&[HR]);
        assert!(passes(&limit(&[]), &[]));
        assert!(passes(&hr, &all(&[BOTH])));
        assert!(!passes(&hr, &all(&[BOTH, &[NORTH]])));
        assert!(!passes(&hr, &all(&[&[]])));
    }

    #[test]
    fn a_limit_covers_what_is_below_it() {
        let hr = CategoryReaders {
            companies: Vec::new(),
            roles: vec![crate::Reader {
                id: HR.1,
                name: "HR".into(),
            }],
        };
        let mut limits = Limits::default();
        limits.set(1, None, Some(hr.clone()));
        limits.set(2, Some(1), None);
        limits.set(3, Some(2), Some(hr));
        limits.set(4, None, None);
        assert_eq!(limits_in(&limits, Some(3)).len(), 2);
        assert_eq!(limits_in(&limits, Some(2)), vec![limit(&[HR])]);
        assert!(limits_in(&limits, Some(4)).is_empty() && limits_in(&limits, None).is_empty());
        assert_eq!(limits.below(1), vec![1, 2, 3]);
    }
}
