//! Portal customer read doors (`PortalScope` + `portal.knowledge.view` +
//! `knowledge.portal_enabled`): strictly current, published, unexpired
//! `external` articles with no staff identifiers, vote totals or record links.
//! `partner` articles stay at staff-only reach until Platform distinguishes
//! partner accounts from customer accounts.
use crate::{
    categories::{self, Category},
    files::ArticleFile,
    readers, Knowledge, PORTAL_ENABLED, PORTAL_HOOKS, PORTAL_VIEW,
};
use bilibi_authz::authorize_portal;
use bilibi_database::{Change, Db, Error, Result};
use bilibi_module_registry::Catalog;
use bilibi_settings::{Settings, Target as SettingTarget};
use bilibi_tenancy::{PortalScope, ProofClient, ProofFuture, ReadClient};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use tokio_postgres::{GenericClient, Row, Transaction};

static INSTALLED_PORTAL_HOOKS: OnceLock<Vec<&'static PortalVisibilityHook>> = OnceLock::new();

/// Optional consumer hook allowing an installed Domain to gate portal Help.
pub struct PortalVisibilityHook {
    pub check: for<'a> fn(&'a dyn ProofClient, &'a PortalScope) -> ProofFuture<'a, bool>,
}

fn portal_help_hook_failed(id: &str) {
    bilibi_module_registry::server_log!(
        Warning,
        "Knowledge portal Help contribution failed"
            => "Knowledge portal Help contribution failed: {id}",
        detail: id,
    );
}

fn valid_language_preference(codes: &[String]) -> bool {
    match codes {
        [exact] => crate::valid_code(exact),
        [exact, base] => {
            crate::valid_code(exact)
                && exact
                    .split_once('-')
                    .is_some_and(|(primary, _)| primary == base.as_str())
        }
        _ => false,
    }
}

/// Independent, best-effort contributions under [`crate::PORTAL_HELP_HOOKS`].
/// Visibility remains exclusively with [`PortalVisibilityHook`] and Core.
pub enum PortalHelpHook {
    /// Return language codes in preference order (exact locale, then base), or an empty list.
    PreferredLanguage(
        for<'a> fn(&'a dyn ReadClient, &'a PortalScope) -> ProofFuture<'a, Vec<String>>,
    ),
    /// Every successful article navigation, with the article and published revision IDs.
    ArticleOpen(
        for<'a> fn(&'a Transaction<'_>, &'a PortalScope, i64, i64) -> ProofFuture<'a, Vec<Change>>,
    ),
    /// A submitted, nonblank search, including a miss. Treat the text as private.
    Search(for<'a> fn(&'a Transaction<'_>, i64, i64, &'a str) -> ProofFuture<'a, Vec<Change>>),
}

pub(crate) enum HelpActivity<'a> {
    Search(&'a str),
    ArticleOpen(&'a CustomerArticle),
}

pub(crate) enum SearchMode {
    Detailed,
    Submitted,
    List,
}

#[derive(Clone, Debug)]
pub struct CustomerQuery {
    pub text: String,
    pub category_id: Option<i64>,
    pub language: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

impl Default for CustomerQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            category_id: None,
            language: None,
            page: 1,
            page_size: 25,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomerArticle {
    pub article_id: i64,
    pub revision_id: i64,
    pub language: String,
    pub title: String,
    pub summary: String,
    pub body_markdown: String,
    pub category_id: Option<i64>,
    pub tags: Vec<String>,
    pub published_at: String,
    pub verified_at: String,
    pub files: Vec<ArticleFile>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CustomerDiscovery {
    pub categories: Vec<Category>,
    pub articles: Vec<CustomerArticle>,
    pub total: i64,
}

pub(crate) async fn portal_is_enabled(
    settings: &Settings,
    client: &(impl GenericClient + Sync),
    tenant: i64,
) -> Result<bool> {
    let row = client
        .query_opt(
            "SELECT value FROM base_settings \
             WHERE key=$1 AND tenant_id=$2 AND scope_type='tenant' AND scope_id=$2",
            &[&PORTAL_ENABLED, &tenant],
        )
        .await?;
    if let Some(r) = row {
        let val: serde_json::Value = r.get(0);
        return Ok(val.as_bool().unwrap_or(true));
    }
    Ok(settings
        .get_global(client, PORTAL_ENABLED)
        .await?
        .as_bool()
        .unwrap_or(true))
}

pub(crate) async fn portal_enabled_proof(client: &dyn ProofClient, tenant: i64) -> Result<bool> {
    let row = client
        .query_opt(
            "SELECT value FROM base_settings \
             WHERE key=$1 AND tenant_id=$2 AND scope_type='tenant' AND scope_id=$2",
            &[&PORTAL_ENABLED, &tenant],
        )
        .await?;
    if let Some(r) = row {
        let val: serde_json::Value = r.get(0);
        return Ok(val.as_bool().unwrap_or(true));
    }
    let global = client
        .query_opt(
            "SELECT value FROM base_settings \
             WHERE key=$1 AND scope_type='global' AND scope_id=0",
            &[&PORTAL_ENABLED],
        )
        .await?;
    Ok(global.is_none_or(|r| r.get::<_, serde_json::Value>(0).as_bool().unwrap_or(true)))
}

pub(crate) fn collect_portal_hooks(
    catalog: &Catalog,
) -> bilibi_module_registry::Result<Vec<&'static PortalVisibilityHook>> {
    let hooks = catalog
        .entries::<PortalVisibilityHook>(PORTAL_HOOKS)?
        .iter()
        .map(|entry| entry.get::<PortalVisibilityHook>())
        .collect::<bilibi_module_registry::Result<Vec<_>>>()?;
    let _ = INSTALLED_PORTAL_HOOKS.set(hooks.clone());
    Ok(hooks)
}

pub(crate) async fn enforce_portal_hooks(
    client: &dyn ProofClient,
    portal: &PortalScope,
    hooks: &[&'static PortalVisibilityHook],
) -> Result<()> {
    for hook in hooks {
        if !(hook.check)(client, portal).await? {
            return Err(Error::NotFound);
        }
    }
    Ok(())
}

pub(crate) async fn enforce_installed_portal_hooks(
    client: &dyn ProofClient,
    portal: &PortalScope,
) -> Result<()> {
    let Some(hooks) = INSTALLED_PORTAL_HOOKS.get() else {
        return Err(Error::NotFound);
    };
    enforce_portal_hooks(client, portal, hooks).await
}

fn decode_customer_article(row: &Row, files: Vec<ArticleFile>) -> CustomerArticle {
    CustomerArticle {
        article_id: row.get(0),
        revision_id: row.get(1),
        language: row.get(2),
        title: row.get(3),
        summary: row.get(4),
        body_markdown: row.get(5),
        category_id: row.get(6),
        tags: row.get(7),
        published_at: row.get(8),
        verified_at: row.get(9),
        files,
    }
}

impl Knowledge {
    async fn check_portal_access(
        &self,
        client: &(impl GenericClient + Sync),
        portal: &PortalScope,
    ) -> Result<PortalScope> {
        let fresh = PortalScope::seal(self.authentication.reprove(client, portal.scope()).await?)?;
        authorize_portal(client, &fresh, PORTAL_VIEW).await?;
        let allowed = self
            .settings
            .get(client, fresh.scope(), SettingTarget::Tenant, PORTAL_ENABLED)
            .await?
            .value
            .as_bool()
            .unwrap_or(true);
        if !allowed {
            return Err(Error::NotFound);
        }
        enforce_portal_hooks(client, &fresh, &self.portal_hooks).await?;
        Ok(fresh)
    }

    pub async fn portal_article(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        article_id: i64,
    ) -> Result<CustomerArticle> {
        let client = db.get().await?;
        self.portal_article_on(&**client, portal, article_id).await
    }

    pub async fn portal_article_on(
        &self,
        client: &(impl GenericClient + Sync),
        portal: &PortalScope,
        article_id: i64,
    ) -> Result<CustomerArticle> {
        let (fresh, row) = self.portal_row(client, portal, article_id).await?;
        let attached = self
            .readable_files(client, fresh.scope(), row.get(1))
            .await?;
        Ok(decode_customer_article(&row, attached))
    }

    pub(crate) async fn portal_revision_id(
        &self,
        client: &(impl GenericClient + Sync),
        portal: &PortalScope,
        article_id: i64,
    ) -> Result<i64> {
        let (_, row) = self.portal_row(client, portal, article_id).await?;
        Ok(row.get(1))
    }

    async fn portal_row(
        &self,
        client: &(impl GenericClient + Sync),
        portal: &PortalScope,
        article_id: i64,
    ) -> Result<(PortalScope, Row)> {
        let fresh = self.check_portal_access(client, portal).await?;
        if article_id <= 0 {
            return Err(Error::NotFound);
        }
        let closed = readers::closed(client, fresh.scope()).await?;
        let row = client
            .query_opt(
                "SELECT a.id, r.id, a.language, r.title, r.summary, r.body_markdown, \
                    r.category_id, r.tags, \
                    COALESCE(to_json(r.published_at)#>>'{}', ''), \
                    COALESCE(to_json(r.verified_at)#>>'{}', COALESCE(to_json(r.published_at)#>>'{}', '')) \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
                 WHERE a.tenant_id=$1 AND a.id=$2 AND a.deleted_at IS NULL \
                   AND r.status='published' AND r.audience='external' \
                   AND (r.expires_at IS NULL OR r.expires_at > now()) \
                   AND (r.category_id = ANY($3)) IS NOT TRUE",
                &[&fresh.scope().tenant(), &article_id, &closed],
            )
            .await?
            .ok_or(Error::NotFound)?;
        Ok((fresh, row))
    }

    pub async fn portal_categories(
        &self,
        db: &mut Db,
        portal: &PortalScope,
    ) -> Result<Vec<Category>> {
        let client = db.get().await?;
        let fresh = self.check_portal_access(&**client, portal).await?;
        categories::categories_on(&**client, fresh.scope(), "external").await
    }

    pub async fn portal_search(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        query: &CustomerQuery,
    ) -> Result<CustomerDiscovery> {
        self.search_portal(db, portal, query, SearchMode::Detailed)
            .await
    }

    pub(crate) async fn search_portal(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        query: &CustomerQuery,
        mode: SearchMode,
    ) -> Result<CustomerDiscovery> {
        let client = db.get().await?;
        let fresh = self.check_portal_access(&**client, portal).await?;
        let tenant = fresh.scope().tenant();
        let closed = readers::closed(&**client, fresh.scope()).await?;
        let cats = categories::categories_on(&**client, fresh.scope(), "external").await?;
        let text = query.text.trim();
        let page = query.page.max(1);
        let size = if query.page_size <= 0 {
            25
        } else {
            query.page_size.min(50)
        };
        let offset = (page - 1) * size;
        let lang = query
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let details = matches!(mode, SearchMode::Detailed);
        let mut preferred = Vec::new();
        if lang.is_none() {
            for (id, hook) in &self.portal_help_hooks {
                if let PortalHelpHook::PreferredLanguage(read) = hook {
                    match read(&**client, &fresh).await {
                        Ok(codes) if codes.is_empty() => continue,
                        Ok(codes) if valid_language_preference(&codes) => {
                            preferred = codes;
                            break;
                        }
                        Ok(_) | Err(_) => portal_help_hook_failed(id),
                    }
                }
            }
        }

        let rows = client
            .query(
                "SELECT a.id, r.id, a.language, r.title, r.summary, CASE WHEN $7 THEN r.body_markdown ELSE '' END, \
                    r.category_id, r.tags, \
                    COALESCE(to_json(r.published_at)#>>'{}', ''), \
                    COALESCE(to_json(r.verified_at)#>>'{}', COALESCE(to_json(r.published_at)#>>'{}', '')), \
                    COUNT(*) OVER ()::bigint \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
                   AND r.status='published' AND r.audience='external' \
                   AND (r.expires_at IS NULL OR r.expires_at > now()) \
                   AND ($2::bigint IS NULL OR r.category_id=$2) \
                   AND (r.category_id = ANY($9)) IS NOT TRUE \
                   AND ($3::text IS NULL OR a.language=$3) \
                   AND ($4='' OR core_knowledge_search_terms('english', r.title, '', r.summary, r.body_markdown, '') \
                                @@ websearch_to_tsquery('english', $4) \
                        OR core_knowledge_search_terms('simple', bilibi_searchable(r.title), '', \
                                bilibi_searchable(r.summary), bilibi_searchable(r.body_markdown), '') \
                                @@ websearch_to_tsquery('simple', bilibi_searchable($4))) \
                 ORDER BY array_position($8::text[], a.language) NULLS LAST, r.useful_count DESC, r.published_at DESC, a.id DESC \
                 LIMIT $5 OFFSET $6",
                &[&tenant, &query.category_id, &lang, &text, &size, &offset, &details, &preferred, &closed],
            )
            .await?;

        let total = rows.first().map_or(0, |r| r.get(10));
        let mut articles = Vec::with_capacity(rows.len());
        for row in &rows {
            let rev_id: i64 = row.get(1);
            let attached = if details {
                self.readable_files(&**client, fresh.scope(), rev_id)
                    .await?
            } else {
                Vec::new()
            };
            articles.push(decode_customer_article(row, attached));
        }
        if !text.is_empty() && matches!(mode, SearchMode::Submitted) {
            self.record_help_activity(db, &fresh, HelpActivity::Search(text))
                .await;
        }
        Ok(CustomerDiscovery {
            categories: cats,
            articles,
            total,
        })
    }

    pub(crate) async fn record_help_activity(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        activity: HelpActivity<'_>,
    ) {
        for (id, hook) in &self.portal_help_hooks {
            let result = async {
                // Only acquire a write connection for a matching contribution.
                let begin = async {
                    self.boundary
                        .begin(db.get_mut().await?, portal.mutation_context(*id))
                        .await
                };
                let (mut tx, changes) = match (hook, &activity) {
                    (PortalHelpHook::Search(search), HelpActivity::Search(text)) => {
                        let tx = begin.await?;
                        let changes = search(
                            tx.sql(),
                            portal.scope().tenant(),
                            portal.person().get(),
                            text,
                        )
                        .await?;
                        (tx, changes)
                    }
                    (PortalHelpHook::ArticleOpen(open), HelpActivity::ArticleOpen(article)) => {
                        let tx = begin.await?;
                        let changes =
                            open(tx.sql(), portal, article.article_id, article.revision_id).await?;
                        (tx, changes)
                    }
                    _ => return Ok(()),
                };
                if changes.is_empty() {
                    return tx.rollback().await;
                }
                for change in changes {
                    tx.record(change).await?;
                }
                tx.commit().await
            }
            .await;
            if result.is_err() {
                portal_help_hook_failed(id);
            }
        }
    }

    /// Whether `/portal/help` is visible to
    /// `portal` right now (`knowledge.portal_enabled` and every installed
    /// `PortalVisibilityHook::check`).
    pub async fn portal_visible(&self, db: &Db, portal: &PortalScope) -> Result<bool> {
        let client = db.get().await?;
        match self.check_portal_access(&**client, portal).await {
            Ok(_) => Ok(true),
            Err(Error::NotFound | Error::Forbidden) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// Distinct languages with at least one current published `external`
    /// article in this tenant.
    pub async fn portal_languages(
        &self,
        db: &mut Db,
        portal: &PortalScope,
    ) -> Result<Vec<(String, String)>> {
        let client = db.get().await?;
        let fresh = self.check_portal_access(&**client, portal).await?;
        let closed = readers::closed(&**client, fresh.scope()).await?;
        let rows = client
            .query(
                "SELECT DISTINCT a.language, COALESCE(l.name, a.language) \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id=a.tenant_id AND r.id=a.published_revision_id AND r.deleted_at IS NULL \
                 LEFT JOIN core_knowledge_languages l \
                   ON l.tenant_id=a.tenant_id AND l.code=a.language \
                 WHERE a.tenant_id=$1 AND a.deleted_at IS NULL \
                   AND r.status='published' AND r.audience='external' \
                   AND (r.expires_at IS NULL OR r.expires_at > now()) \
                   AND (r.category_id = ANY($2)) IS NOT TRUE \
                 ORDER BY 1 ASC",
                &[&fresh.scope().tenant(), &closed],
            )
            .await?;
        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }
}
