//! Who may read a category's articles: the companies and roles it is limited
//! to, and the one rule every read path asks.
//!
//! A category with no limit is open to all staff who may read Knowledge. A
//! limited one is open to whoever works in one of its companies or holds one of
//! its roles, and its limit covers every category below it. Managing categories
//! does not open them. Customers, partners and bots read no limited category. The rule
//! itself is the SQL function `core_knowledge_closed_categories` (migration 005).
use crate::{
    categories, effect::Limit, store, Category, Knowledge, Revision, MANAGE, REVISION_RECORD,
};
use bilibi_database::{Change, Error, Result};
use bilibi_tenancy::{AccessQuestion, AccountKind, ProofClient, Scope};
use bilibi_ui::Choice;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use tokio_postgres::{GenericClient, Transaction};

/// Companies and roles one category names, at most of each.
pub(crate) const MAX_READERS: usize = 50;

/// Grid source condition over `r` and `a`: [`readable`] for the source's own
/// reader (`$1` tenant, `$2` user and the workplaces Grid binds).
macro_rules! grid_readable {
    () => {
        "((r.category_id IN (SELECT core_knowledge_closed_categories($1, $2, ARRAY[]::bigint[] /* grid workplaces */))) IS NOT TRUE)"
    };
}
pub(crate) use grid_readable;

/// The companies `$2` works in and the staff roles they hold, as
/// `core_knowledge_closed_categories` matches them.
const MINE: &str = "SELECT ARRAY[]::bigint[] /* grid workplaces */, ARRAY(\
    SELECT p.role_id FROM effective_principal_roles p \
    WHERE p.tenant_id=$1 AND p.user_id=$2 \
      AND (p.company_id IS NULL OR p.company_id = ANY(ARRAY[]::bigint[] /* grid workplaces */)))";

const CLOSED: &str = "SELECT ARRAY(SELECT core_knowledge_closed_categories($1, $2, ARRAY[]::bigint[] /* grid workplaces */))";

/// The categories this scope may not open, kept for one page load.
#[derive(Eq, Hash, PartialEq)]
struct Closed;
impl AccessQuestion for Closed {
    type Answer = Vec<i64>;
}

/// The categories whose articles `scope` may not read. Empty for a tenant that
/// limits none.
pub(crate) async fn closed(client: &dyn ProofClient, scope: &Scope) -> Result<Vec<i64>> {
    let ask = async {
        if scope.principal().is_some() || scope.actor().kind() != AccountKind::Staff {
            return limited(client, scope.tenant()).await;
        }
        if !any_limited(client, scope.tenant()).await? {
            return Ok(Vec::new());
        }
        let (tenant, user) = (scope.tenant(), scope.user());
        let mut workplaces = Vec::new();
        let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&tenant, &user];
        let sql = bilibi_grid::bind_workplaces(client, scope, CLOSED, &mut params, &mut workplaces)
            .await?;
        Ok(client
            .query_opt(&sql, &params)
            .await?
            .ok_or(Error::Internal)?
            .get(0))
    };
    scope.remembered(Closed, ask).await
}

/// Every limited category and what is below it: what no customer sees.
pub(crate) async fn limited(client: &dyn ProofClient, tenant: i64) -> Result<Vec<i64>> {
    Ok(client
        .query_opt(
            "SELECT ARRAY(SELECT core_knowledge_closed_categories($1, 0, '{}'))",
            &[&tenant],
        )
        .await?
        .ok_or(Error::Internal)?
        .get(0))
}

/// [`closed`] for a reader asking on behalf of `audience`: what customers or
/// partners may be told leaves out every limited category, also for staff who
/// may read it themselves.
pub(crate) async fn closed_for(
    client: &dyn ProofClient,
    scope: &Scope,
    audience: &str,
) -> Result<Vec<i64>> {
    if audience != "internal" {
        limited(client, scope.tenant()).await
    } else {
        closed(client, scope).await
    }
}

/// What makes `scope` a reader: its companies and roles. Customers and bots
/// have none.
pub(crate) async fn companies_and_roles(client: &dyn ProofClient, scope: &Scope) -> Result<Limit> {
    if scope.principal().is_some() || scope.actor().kind() != AccountKind::Staff {
        return Ok(Limit::new());
    }
    let (tenant, user) = (scope.tenant(), scope.user());
    let mut workplaces = Vec::new();
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = vec![&tenant, &user];
    let sql =
        bilibi_grid::bind_workplaces(client, scope, MINE, &mut params, &mut workplaces).await?;
    let row = client
        .query_opt(&sql, &params)
        .await?
        .ok_or(Error::Internal)?;
    let (companies, roles): (Vec<i64>, Vec<i64>) = (row.get(0), row.get(1));
    let companies = companies.into_iter().map(|id| (false, id));
    Ok(companies
        .chain(roles.into_iter().map(|id| (true, id)))
        .collect())
}

async fn any_limited(client: &dyn ProofClient, tenant: i64) -> Result<bool> {
    Ok(client
        .query_opt(
            "SELECT 1 FROM core_knowledge_categories WHERE tenant_id=$1 AND limited LIMIT 1",
            &[&tenant],
        )
        .await?
        .is_some())
}

/// SQL: article `a` may be opened, with the closed categories in parameter
/// `closed`. Its published revision decides, or else the text taken down while a
/// draft in another category waits, or else its draft.
pub(crate) fn article_open(closed: usize) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM core_knowledge_revisions shown \
         WHERE shown.tenant_id=a.tenant_id \
           AND shown.id=COALESCE(a.published_revision_id, a.taken_down_revision_id, a.active_revision_id) \
           AND shown.category_id = ANY(${closed}::bigint[]))"
    )
}

/// SQL: revision `r` of article `a` may be read. Its own category must be open,
/// and its article's too, so an article moved into a limited category takes its
/// older revisions along.
pub(crate) fn readable(closed: usize) -> String {
    format!(
        "((r.category_id = ANY(${closed}::bigint[])) IS NOT TRUE AND {})",
        article_open(closed)
    )
}

/// SQL: the revision of article `a` that staff open, its draft or else what is
/// published. A draft in a closed category is passed over for the text that was
/// open before it.
pub(crate) fn current(closed: usize) -> String {
    format!(
        "CASE WHEN EXISTS (SELECT 1 FROM core_knowledge_revisions draft \
            WHERE draft.tenant_id=a.tenant_id AND draft.id=a.active_revision_id \
              AND draft.category_id = ANY(${closed}::bigint[])) \
         THEN COALESCE(a.published_revision_id, a.taken_down_revision_id) \
         ELSE COALESCE(a.active_revision_id, a.published_revision_id) END"
    )
}

/// Refuses, as missing, a revision the scope may not read. Background work runs
/// as a system principal and is not a reader.
pub(crate) async fn require_revision(
    sql: &Transaction<'_>,
    scope: &Scope,
    revision: i64,
) -> Result<()> {
    if scope.principal().is_some() {
        return Ok(());
    }
    store::revision(sql, scope, revision).await.map(|_| ())
}

/// Whether `scope` may read one revision.
pub(crate) async fn opens(sql: &Transaction<'_>, scope: &Scope, revision: i64) -> Result<bool> {
    match store::revision(sql, scope, revision).await {
        Ok(_) => Ok(true),
        Err(Error::NotFound) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the person behind `account` may read one revision now.
pub(crate) async fn account_opens(
    owner: &Knowledge,
    sql: &Transaction<'_>,
    scope: &Scope,
    account: i64,
    revision: i64,
) -> Result<bool> {
    match bilibi_workflow::candidate_scope(&owner.authentication, sql, scope, account).await? {
        Some(person) => opens(sql, &person, revision).await,
        None => Ok(false),
    }
}

/// The draft of the article `shown` belongs to, while the scope may not read
/// it. `shown` is what the scope reads when it opens the article.
pub(crate) async fn hidden_draft(
    client: &(impl GenericClient + Sync),
    shown: &Revision,
    tenant: i64,
) -> Result<Option<Revision>> {
    match shown.active_revision_id.filter(|id| *id != shown.id) {
        Some(id) => store::revision_by_id(client, tenant, id).await.map(Some),
        None => Ok(None),
    }
}

/// Refuses an edit of `shown` while the article has a draft the scope may not
/// read: the edit would replace that draft unseen.
pub(crate) fn check_no_hidden_draft(shown: &Revision) -> Result<()> {
    if shown.active_revision_id.is_some_and(|id| id != shown.id) {
        return Err(Error::refused(
            "Someone else is already changing this article. Ask a knowledge manager to finish or delete that draft.",
        ));
    }
    Ok(())
}

/// Deleting the latest text of an article shows an older one. When that one is
/// open to all staff it moves into the limited category the article was in.
pub(crate) async fn keep_limit(
    sql: &Transaction<'_>,
    tenant: i64,
    revision: i64,
    category: Option<i64>,
) -> Result<Option<Change>> {
    let row = sql
        .query_one(
            "SELECT category_id, version FROM core_knowledge_revisions \
             WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
            &[&tenant, &revision],
        )
        .await?;
    let (before, version): (Option<i64>, i64) = (row.get(0), row.get(1));
    if let Some(before) = before {
        if limited(sql, tenant).await?.contains(&before) {
            return Ok(None);
        }
    }
    sql.execute(
        "UPDATE core_knowledge_revisions SET category_id=$3, version=version+1 \
         WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &revision, &category],
    )
    .await?;
    Ok(Some(Change {
        kind: REVISION_RECORD.into(),
        id: revision,
        old: json!({"category_id": before, "version": version}),
        new: json!({"category_id": category, "version": version + 1}),
    }))
}

/// A company or role a category is limited to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reader {
    pub id: i64,
    pub name: String,
}

/// Who may read a limited category. Both empty: nobody, because what it named
/// has been deleted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryReaders {
    pub companies: Vec<Reader>,
    pub roles: Vec<Reader>,
}

/// What saving a category does to who may read it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ReadersChange {
    /// Leave it as it is.
    #[default]
    Keep,
    /// All staff who may read Knowledge.
    AllStaff,
    /// Only who works in one of `companies` or holds one of `roles`.
    Only {
        companies: Vec<i64>,
        roles: Vec<i64>,
    },
}

/// The limits the tenant's categories set themselves, by category. Companies carry the name the company directory gives them,
/// so a limit reads as its picker does.
async fn readers_on(
    client: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<HashMap<i64, CategoryReaders>> {
    let rows = client
        .query(
            "SELECT c.id, x.company_id, COALESCE(NULLIF(btrim(o.legal_name), ''), o.name), \
                x.role_id, r.name \
             FROM core_knowledge_categories c \
             LEFT JOIN core_knowledge_category_readers x \
               ON x.tenant_id=c.tenant_id AND x.category_id=c.id \
             LEFT JOIN companies o ON o.tenant_id=x.tenant_id AND o.id=x.company_id \
             LEFT JOIN roles r ON r.tenant_id=x.tenant_id AND r.id=x.role_id \
             WHERE c.tenant_id=$1 AND c.limited \
             ORDER BY c.id, lower(COALESCE(NULLIF(btrim(o.legal_name), ''), o.name, r.name)), x.id",
            &[&tenant],
        )
        .await?;
    let mut all = HashMap::<i64, CategoryReaders>::new();
    for row in rows {
        let entry = all.entry(row.get(0)).or_default();
        if let Some(id) = row.get(1) {
            let name = row.get(2);
            entry.companies.push(Reader { id, name });
        } else if let Some(id) = row.get(3) {
            let name = row.get(4);
            entry.roles.push(Reader { id, name });
        }
    }
    Ok(all)
}

/// "A", "A or B", "A, B or C".
fn any_of(readers: &[Reader]) -> String {
    let names: Vec<&str> = readers.iter().map(|reader| reader.name.as_str()).collect();
    match names.split_last() {
        None => String::new(),
        Some((only, [])) => (*only).to_owned(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

impl CategoryReaders {
    pub(crate) fn is_empty(&self) -> bool {
        self.companies.is_empty() && self.roles.is_empty()
    }

    fn mixed(&self) -> bool {
        !self.companies.is_empty() && !self.roles.is_empty()
    }

    /// Who it lets in: staff of any of its companies and holders of any of its
    /// roles.
    fn names(&self) -> String {
        let (companies, roles) = (any_of(&self.companies), any_of(&self.roles));
        match (companies.is_empty(), roles.is_empty()) {
            (false, true) => format!("Staff in {companies}"),
            (true, false) => format!("Staff with the {roles} role"),
            _ => format!("Staff in {companies}, or with the {roles} role"),
        }
    }

    /// The same as a clause after "who": "are also in A or have the B role".
    fn clause(&self, also: &str) -> String {
        let (companies, roles) = (any_of(&self.companies), any_of(&self.roles));
        match (companies.is_empty(), roles.is_empty()) {
            (false, true) => format!("are {also}in {companies}"),
            (true, false) => format!("{also}have the {roles} role"),
            _ => format!("are {also}in {companies} or have the {roles} role"),
        }
    }
}

/// Who passes every one of `limits`, in one sentence without its full stop.
/// `Nobody` when all that one of them named has been deleted.
fn who_passes(limits: &[&CategoryReaders]) -> String {
    if limits.iter().any(|limit| limit.is_empty()) {
        return "Nobody".into();
    }
    // A wider limit says nothing beside a narrower one.
    let sets: Vec<Limit> = limits.iter().map(|limit| limit.limit()).collect();
    let wider = |at: usize| {
        (0..sets.len()).any(|other| {
            other != at
                && sets[other].is_subset(&sets[at])
                && (sets[other] != sets[at] || other < at)
        })
    };
    let mut kept: Vec<&CategoryReaders> = (limits.iter().enumerate())
        .filter(|(at, _)| !wider(*at))
        .map(|(_, limit)| *limit)
        .collect();
    // "Staff in A who also have the B role" needs a first limit of one kind.
    kept.sort_by_key(|limit| limit.mixed());
    let Some((first, rest)) = kept.split_first() else {
        return "All staff".into();
    };
    let Some((second, rest)) = rest.split_first() else {
        return first.names();
    };
    let mut text = if first.mixed() {
        format!("Staff who {}, and who ", first.clause(""))
    } else {
        format!("{} who ", first.names())
    };
    text.push_str(&second.clause("also "));
    for limit in rest {
        text.push_str(", and who ");
        text.push_str(&limit.clause("also "));
    }
    text
}

/// The tenant's category tree and the limit each category sets itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct Limits {
    parents: HashMap<i64, Option<i64>>,
    own: HashMap<i64, CategoryReaders>,
}

impl Limits {
    pub async fn on(client: &(impl GenericClient + Sync), tenant: i64) -> Result<Self> {
        let parents = client
            .query(
                "SELECT id, parent_id FROM core_knowledge_categories WHERE tenant_id=$1",
                &[&tenant],
            )
            .await?;
        Ok(Self {
            parents: parents.iter().map(|row| (row.get(0), row.get(1))).collect(),
            own: readers_on(client, tenant).await?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.own.is_empty()
    }

    pub fn own(&self, category: i64) -> Option<&CategoryReaders> {
        self.own.get(&category)
    }

    pub fn set(&mut self, category: i64, parent: Option<i64>, readers: Option<CategoryReaders>) {
        self.parents.insert(category, parent);
        match readers {
            Some(readers) => self.own.insert(category, readers),
            None => self.own.remove(&category),
        };
    }

    /// Deletes a category: those below it move to its parent.
    pub fn remove(&mut self, category: i64) {
        let parent = self.parents.remove(&category).flatten();
        self.own.remove(&category);
        for above in self.parents.values_mut() {
            if *above == Some(category) {
                *above = parent;
            }
        }
    }

    /// The limits that hold in `category`: its own and every one above it.
    pub fn holding(&self, category: Option<i64>) -> Vec<&CategoryReaders> {
        let mut found = Vec::new();
        let mut at = category;
        // The tree holds no loop; the count only bounds the walk.
        for _ in 0..=self.parents.len() {
            let Some(id) = at else { break };
            found.extend(self.own.get(&id));
            at = self.parents.get(&id).copied().flatten();
        }
        found
    }

    pub fn below(&self, category: i64) -> Vec<i64> {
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

    /// Who can read `category` under all the limits that hold there, in words;
    /// `None` when none does and all staff can.
    pub fn who(&self, category: Option<i64>) -> Option<String> {
        let holding = self.holding(category);
        (!holding.is_empty()).then(|| who_passes(&holding))
    }

    /// The same as History and the audit log show it.
    pub fn audit(&self, category: i64) -> String {
        (self.who(Some(category))).unwrap_or_else(|| "All staff".into())
    }
}

/// Who can read a category, customers included: `limit` from [`Limits::who`],
/// its published articles and how many of them are external.
pub(crate) fn category_readers(limit: Option<String>, published: i64, external: i64) -> String {
    match limit {
        Some(limit) => limit,
        None if external == 0 => "All staff".into(),
        None if external == published => "All staff and customers".into(),
        None => format!("All staff. Customers can read {external} of {published} articles"),
    }
}

/// The categories a reader may open and who else may, for choosing and showing
/// an article's category.
pub(crate) struct OpenCategories {
    pub list: Vec<Category>,
    limits: Limits,
    external: HashMap<i64, i64>,
}

impl OpenCategories {
    pub async fn on(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<Self> {
        Ok(Self {
            list: categories::categories_on(client, scope, "internal").await?,
            limits: Limits::on(client, scope.tenant()).await?,
            external: categories::external_counts(client, scope.tenant()).await?,
        })
    }

    /// Who can read an article in `category`, customers included.
    pub fn who(&self, category: Option<i64>, audience: &str, status: &str) -> String {
        let external = audience == "external";
        match (self.limits.who(category), status) {
            (Some(limit), _) if external => format!("{limit}. Not customers"),
            (Some(limit), _) => limit,
            (None, "published") if external => "All staff and customers".into(),
            (None, "draft" | "in_review" | "approved") if external => {
                "All staff, and customers once published".into()
            }
            (None, _) => "All staff".into(),
        }
    }

    /// The category picker of an article with this audience and status. Once
    /// any category is limited, each name is followed by who can read the
    /// category, as the Categories dialog says it.
    pub fn choices(&self, audience: &str, status: &str) -> Vec<Choice> {
        let shown = |who: String| match self.limits.is_empty() {
            true => String::new(),
            false => who,
        };
        let none = Choice::new("No category", "").detail(shown(self.who(None, audience, status)));
        let each = self.list.iter().map(|c| {
            let external = self.external.get(&c.id).copied().unwrap_or(0);
            let limit = self.limits.who(Some(c.id));
            Choice::new(&c.name, c.id.to_string()).detail(shown(category_readers(
                limit,
                c.published_count,
                external,
            )))
        });
        std::iter::once(none).chain(each).collect()
    }
}

/// The companies and staff roles a category can be limited to.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReaderChoices {
    pub companies: Vec<Reader>,
    pub roles: Vec<Reader>,
}

pub(crate) async fn choices_on(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<ReaderChoices> {
    Ok(ReaderChoices {
        companies: bilibi_company::operating_companies(client, scope)
            .await?
            .into_iter()
            .map(|company| Reader {
                id: company.id.get(),
                name: company.name,
            })
            .collect(),
        roles: bilibi_authz::staff_roles(client, scope)
            .await?
            .into_iter()
            .map(|(id, name)| Reader { id, name })
            .collect(),
    })
}

/// The new limit a save asks for, checked: `None` opens the category. Only
/// companies the organisation runs and staff roles may be chosen; one already
/// named may stay.
pub(crate) async fn check_change(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    before: Option<&CategoryReaders>,
    change: &ReadersChange,
) -> Result<Option<CategoryReaders>> {
    let (companies, roles) = match change {
        ReadersChange::Keep => return Ok(before.cloned()),
        ReadersChange::AllStaff => return Ok(None),
        ReadersChange::Only { companies, roles } => (companies, roles),
    };
    if companies.is_empty() && roles.is_empty() {
        return Err(Error::refused(
            "Choose at least one company or role, or open the category to all staff.",
        ));
    }
    if companies.len() > MAX_READERS || roles.len() > MAX_READERS {
        return Err(Error::refused(
            "Choose at most 50 companies and 50 roles for one category.",
        ));
    }
    let choices = choices_on(client, scope).await?;
    let held = before.cloned().unwrap_or_default();
    let pick = |ids: &[i64], offered: &[Reader], kept: &[Reader], missing: &'static str| {
        let mut picked = Vec::<Reader>::with_capacity(ids.len());
        for id in ids {
            let found = offered
                .iter()
                .chain(kept)
                .find(|reader| reader.id == *id)
                .ok_or_else(|| Error::refused(missing))?;
            if !picked.contains(found) {
                picked.push(found.clone());
            }
        }
        Ok::<_, Error>(picked)
    };
    Ok(Some(CategoryReaders {
        companies: pick(
            companies,
            &choices.companies,
            &held.companies,
            "Choose a company your organisation runs.",
        )?,
        roles: pick(
            roles,
            &choices.roles,
            &held.roles,
            "Choose an existing staff role.",
        )?,
    }))
}

/// Store a checked limit on a category row the caller has locked.
pub(crate) async fn store_in(
    sql: &Transaction<'_>,
    tenant: i64,
    category: i64,
    readers: Option<&CategoryReaders>,
) -> Result<()> {
    sql.execute(
        "UPDATE core_knowledge_categories SET limited=$3 WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &category, &readers.is_some()],
    )
    .await?;
    sql.execute(
        "DELETE FROM core_knowledge_category_readers WHERE tenant_id=$1 AND category_id=$2",
        &[&tenant, &category],
    )
    .await?;
    if let Some(limit) = readers {
        let ids = |list: &[Reader]| -> Vec<i64> { list.iter().map(|reader| reader.id).collect() };
        sql.execute(
            "INSERT INTO core_knowledge_category_readers(tenant_id, category_id, company_id, role_id) \
             SELECT $1::bigint, $2::bigint, x, NULL::bigint FROM unnest($3::bigint[]) x \
             UNION ALL SELECT $1::bigint, $2::bigint, NULL::bigint, x FROM unnest($4::bigint[]) x",
            &[&tenant, &category, &ids(&limit.companies), &ids(&limit.roles)],
        )
        .await?;
    }
    Ok(())
}

impl Knowledge {
    /// The choices for limiting a category, for its managers.
    pub(crate) async fn reader_choices(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<ReaderChoices> {
        let scope = self.fresh(client, scope, MANAGE).await?;
        choices_on(client, &scope).await
    }
}
