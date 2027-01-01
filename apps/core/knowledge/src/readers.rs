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

/// The limits of the tenant's categories, by category. One with no entry is
/// open to all staff. Companies carry the name the company directory gives them,
/// so a limit reads as its picker does.
pub(crate) async fn readers_on(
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

/// The limit as History and the audit log show it.
pub(crate) fn audit(readers: Option<&CategoryReaders>) -> String {
    readers.map_or_else(|| "All staff".into(), CategoryReaders::names)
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

    /// Who it lets in, in words: staff of any of its companies and holders of
    /// any of its roles; `Nobody` when all it named have been deleted.
    pub(crate) fn names(&self) -> String {
        let companies = any_of(&self.companies);
        let roles = any_of(&self.roles);
        match (companies.is_empty(), roles.is_empty()) {
            (true, true) => "Nobody".into(),
            (false, true) => format!("Staff in {companies}"),
            (true, false) => format!("Staff with the {roles} role"),
            (false, false) => format!("Staff in {companies}, or with the {roles} role"),
        }
    }
}

/// Who may read a category that has the limit `own` and sits under `parent`, in
/// words, with the nearest limit above it; `None` is all staff. `categories`
/// holds every category above it.
pub(crate) fn who_can_read<T: std::ops::Deref<Target = Category>>(
    own: Option<&CategoryReaders>,
    parent: Option<i64>,
    categories: &[T],
    limits: &HashMap<i64, CategoryReaders>,
) -> Option<String> {
    let find = |id: i64| categories.iter().map(|c| &**c).find(|c| c.id == id);
    let mut above = parent.and_then(find);
    // The tree holds no loop; the count only bounds the walk.
    for _ in 0..categories.len() {
        match above {
            Some(parent) if !limits.contains_key(&parent.id) => {
                above = parent.parent_id.and_then(find);
            }
            _ => break,
        }
    }
    let inherited = above.and_then(|parent| Some((parent, limits.get(&parent.id)?)));
    match (own, inherited) {
        (own, None) => own.map(CategoryReaders::names),
        (Some(own), Some(_)) if own.is_empty() => Some(own.names()),
        (Some(own), Some((parent, limit))) if !limit.is_empty() => Some(format!(
            "{}. “{}” above also limits them to s{}",
            own.names(),
            parent.name,
            &limit.names()[1..]
        )),
        (_, Some((parent, limit))) => Some(format!("{} (from “{}”)", limit.names(), parent.name)),
    }
}

/// The categories a reader may open and who else may, for choosing and showing
/// an article's category.
pub(crate) struct OpenCategories {
    pub list: Vec<Category>,
    limits: HashMap<i64, CategoryReaders>,
}

impl OpenCategories {
    pub async fn on(client: &(impl GenericClient + Sync), scope: &Scope) -> Result<Self> {
        Ok(Self {
            list: categories::categories_on(client, scope, "internal").await?,
            limits: readers_on(client, scope.tenant()).await?,
        })
    }

    fn limit(&self, category: i64) -> Option<String> {
        let all: Vec<&Category> = self.list.iter().collect();
        let parent = all.iter().find(|c| c.id == category)?.parent_id;
        who_can_read(self.limits.get(&category), parent, &all, &self.limits)
    }

    /// Who can read an article in `category`, customers included.
    pub fn who(&self, category: Option<i64>, audience: &str, status: &str) -> String {
        let limit = category.and_then(|id| self.limit(id));
        let external = audience == "external";
        match (limit, status) {
            (Some(limit), _) if external => format!("{limit}. Not customers"),
            (Some(limit), _) => limit,
            (None, "published") if external => "All staff and customers".into(),
            (None, "draft" | "in_review" | "approved") if external => {
                "All staff, and customers once published".into()
            }
            (None, _) => "All staff".into(),
        }
    }

    /// The category picker of an article with this audience and status. Who
    /// could read it there follows each name once any category is limited.
    pub fn choices(&self, audience: &str, status: &str) -> Vec<Choice> {
        let who = |category: Option<i64>| match self.limits.is_empty() {
            true => String::new(),
            false => self.who(category, audience, status),
        };
        let mut choices = vec![Choice::new("No category", "").detail(who(None))];
        choices.extend(
            self.list
                .iter()
                .map(|c| Choice::new(&c.name, c.id.to_string()).detail(who(Some(c.id)))),
        );
        choices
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
