//! User-owned saved SQL.
//! C10 composes these services; it never runs SQL itself.
//! Operator identity and capabilities are rechecked on each call, and every
//! execution outcome uses Audit's recorder (which cannot receive result rows).
use bilibi_audit::console::{self, Guard, Outcome};
pub use bilibi_audit::{
    console::{
        extract_named_parameters, ConsoleAnswer, ConsoleOptions, ConsoleRequest, Parameters,
    },
    RequestInfo,
};
use bilibi_authz::{authorize_operator, CapabilityDefinition, VocabularyContribution, VOCABULARY};
use bilibi_database::{Change, Db, Error, MutationBoundary, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_security::Scope;
use bilibi_tenancy::Authentication;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{sync::Arc, time::SystemTime};
use tokio_postgres::{GenericClient, Row};

pub const LIST: &str = "admin.system.database-table.list";
pub(super) const SEARCH_LIMIT: usize = 200;
pub const EDIT: &str = "admin.system.database-table.edit";
pub const MIGRATION: (&str, &str) = (
    "core-user-004-database-queries",
    include_str!("../migrations/004-database-queries.sql"),
);

pub(crate) const DROP_PROMPT: (&str, &str) = (
    "core-user-014-drop-query-prompt",
    include_str!("../migrations/014-drop-query-prompt.sql"),
);

pub(crate) const SQL_PROVENANCE: (&str, &str) = (
    "core-user-038-database-query-sql-provenance",
    include_str!("../migrations/038-database-query-sql-provenance.sql"),
);

inventory::submit! { Contribution::new(VOCABULARY, "core/user.database-queries", Provenance {
    module: "core/user", source: file!(), line: line!(),
}, &VocabularyContribution {
    capabilities: &[CapabilityDefinition::platform(LIST), CapabilityDefinition::platform(EDIT)],
    domains: &["admin"], verbs: &["list", "edit"], roles: &[], system_principals: &[],
}) }

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("{field} {message}")]
    Validation {
        field: &'static str,
        message: &'static str,
    },
    #[error(transparent)]
    Other(#[from] Error),
}
impl From<tokio_postgres::Error> for QueryError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Other(error.into())
    }
}
pub type Result<T> = std::result::Result<T, QueryError>;
fn invalid(field: &'static str, message: &'static str) -> QueryError {
    QueryError::Validation { field, message }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryInput {
    pub name: String,
    pub sql_query: String,
    #[serde(default)]
    pub description: String,
}
pub(super) fn canonical_line_endings(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

impl QueryInput {
    pub(super) fn canonical(mut self) -> Self {
        for value in [&mut self.name, &mut self.description, &mut self.sql_query] {
            if let std::borrow::Cow::Owned(canonical) = canonical_line_endings(value) {
                *value = canonical;
            }
        }
        self
    }
    pub(super) fn validate(&self) -> Result<()> {
        for (field, value, max, required) in [
            ("name", self.name.as_str(), 150, true),
            ("sql_query", self.sql_query.as_str(), 100_000, true),
            ("description", self.description.as_str(), 100_000, false),
        ] {
            if required && value.trim().is_empty() {
                return Err(invalid(field, "can't be blank"));
            }
            if value.contains('\0') || value.chars().count() > max {
                return Err(invalid(field, "is too long or contains invalid characters"));
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct SavedQuery {
    pub id: i64,
    pub name: String,
    pub slug: String,
    pub sql_query: String,
    pub description: String,
    pub icon: String,
    pub version: i64,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    #[serde(skip)]
    sql_provenance: Option<SqlProvenance>,
}
impl SavedQuery {
    pub fn input(&self) -> QueryInput {
        QueryInput {
            name: self.name.clone(),
            sql_query: self.sql_query.clone(),
            description: self.description.clone(),
        }
    }
    pub(super) fn copy_input(&self) -> QueryInput {
        QueryInput {
            name: format!("{} (Copy)", self.name.chars().take(143).collect::<String>()),
            ..self.input()
        }
    }
    pub(super) fn ai_sql(&self) -> Option<(&str, SystemTime)> {
        self.sql_provenance
            .as_ref()
            .filter(|origin| origin.via_ai)
            .and_then(|origin| {
                origin
                    .at
                    .map(|at| (origin.client.as_deref().unwrap_or(""), at))
            })
    }
    fn snapshot(&self) -> Value {
        json!({"name": self.name, "slug": self.slug, "sql_query": self.sql_query,
            "description": self.description, "icon": self.icon, "version": self.version})
    }
}
#[derive(Clone, Debug)]
struct SqlProvenance {
    by: i64,
    at: Option<SystemTime>,
    via_ai: bool,
    client: Option<String>,
}

impl SqlProvenance {
    fn for_save(actor: &Scope) -> Self {
        let agent = actor.agent();
        Self {
            by: actor.user(),
            at: None,
            via_ai: agent.is_some(),
            client: agent
                .and_then(|agent| agent.client_identity())
                .map(|client| client.as_str().to_owned()),
        }
    }
}

fn saved(row: &Row) -> SavedQuery {
    SavedQuery {
        id: row.get("id"),
        name: row.get("name"),
        slug: row.get("slug"),
        sql_query: row.get("sql_query"),
        description: row.get("description"),
        icon: row.get("icon"),
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        sql_provenance: row
            .get::<_, Option<i64>>("sql_saved_by")
            .map(|by| SqlProvenance {
                by,
                at: row.get("sql_saved_at"),
                via_ai: row.get("sql_saved_via_ai"),
                client: row.get("sql_saved_client"),
            }),
    }
}
#[derive(Clone, Copy, Debug)]
pub enum QueryKey<'a> {
    Id(i64),
    Slug(&'a str),
}
#[derive(Clone, Copy, Debug, Default)]
pub enum Sort {
    #[default]
    Name,
    Description,
    CreatedAt,
    UpdatedAt,
}
impl Sort {
    fn column(self) -> &'static str {
        match self {
            Self::Name => "lower(name)",
            Self::Description => "description",
            Self::CreatedAt => "created_at",
            Self::UpdatedAt => "updated_at",
        }
    }
}
#[derive(Clone, Debug)]
pub struct ListQuery {
    pub search: String,
    pub sort: Sort,
    pub descending: bool,
    pub page: i64,
    pub per_page: i64,
}
impl Default for ListQuery {
    fn default() -> Self {
        Self {
            search: String::new(),
            sort: Sort::Name,
            descending: false,
            page: 1,
            per_page: 25,
        }
    }
}
#[derive(Debug)]
pub struct QueryPage {
    pub entries: Vec<SavedQuery>,
    pub total: i64,
    pub page: i64,
    pub per_page: i64,
    pub last_page: i64,
}

pub struct QueryService {
    mutations: Arc<MutationBoundary>,
    authentication: Arc<Authentication>,
}
impl QueryService {
    pub(crate) fn new(
        mutations: Arc<MutationBoundary>,
        authentication: Arc<Authentication>,
    ) -> Self {
        Self {
            mutations,
            authentication,
        }
    }
    async fn gate(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
        key: &str,
    ) -> bilibi_database::Result<()> {
        self.authentication.reprove(client, actor).await?;
        authorize_operator(client, actor, key).await?;
        Ok(())
    }
    pub(super) async fn write_gate(
        &self,
        client: &(impl GenericClient + Sync),
        actor: &Scope,
    ) -> bilibi_database::Result<()> {
        self.gate(client, actor, EDIT).await?;
        authorize_operator(client, actor, LIST).await?;
        Ok(())
    }
    pub async fn list(&self, db: &mut Db, actor: &Scope, query: &ListQuery) -> Result<QueryPage> {
        let client = db.get_mut_to_read().await.map_err(Error::from)?;
        self.gate(&**client, actor, LIST).await?;
        if query.search.chars().count() > SEARCH_LIMIT
            || query.page < 1
            || !(1..=300).contains(&query.per_page)
        {
            return Err(Error::Invalid.into());
        }
        let offset = (query.page - 1)
            .checked_mul(query.per_page)
            .ok_or(Error::Invalid)?;
        // The count and page share a snapshot, so concurrent CRUD cannot skew
        // pagination. Search treats wildcard input as literal text.
        let tx = client
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let pattern = format!(
            "%{}%",
            query
                .search
                .trim()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let total = tx.query_one("SELECT count(*) FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND (name ILIKE $3 OR description ILIKE $3)", &[&actor.tenant(), &actor.user(), &pattern]).await?.get(0);
        let direction = if query.descending { "DESC" } else { "ASC" };
        let entries = tx.query(&format!("SELECT * FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND (name ILIKE $3 OR description ILIKE $3) ORDER BY {} {direction},id {direction} LIMIT $4 OFFSET $5", query.sort.column()), &[&actor.tenant(), &actor.user(), &pattern, &query.per_page, &offset]).await?.iter().map(saved).collect();
        tx.rollback().await?;
        Ok(QueryPage {
            entries,
            total,
            page: query.page,
            per_page: query.per_page,
            last_page: (total / query.per_page + i64::from(total % query.per_page != 0)).max(1),
        })
    }
    pub async fn get(&self, db: &Db, actor: &Scope, key: QueryKey<'_>) -> Result<SavedQuery> {
        let client = db.get().await.map_err(Error::from)?;
        self.gate(&**client, actor, LIST).await?;
        fetch(&**client, actor, key, false).await
    }
    pub async fn create(
        &self,
        db: &mut Db,
        actor: &Scope,
        input: &QueryInput,
    ) -> Result<SavedQuery> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                actor.mutation_context("database_query.create"),
            )
            .await?;
        let result = self.create_in(&mut tx, actor, input).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub(super) async fn create_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        input: &QueryInput,
    ) -> Result<SavedQuery> {
        self.write_gate(tx.sql(), actor).await?;
        input.validate()?;
        owner_lock(tx.sql(), actor).await?;
        insert(tx, actor, input, "", Some(&SqlProvenance::for_save(actor))).await
    }
    pub async fn update(
        &self,
        db: &mut Db,
        actor: &Scope,
        key: QueryKey<'_>,
        version: i64,
        input: &QueryInput,
    ) -> Result<SavedQuery> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                actor.mutation_context("database_query.update"),
            )
            .await?;
        let updated = self.update_in(&mut tx, actor, key, version, input).await?;
        tx.commit().await?;
        Ok(updated)
    }
    pub(super) async fn update_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        key: QueryKey<'_>,
        version: i64,
        input: &QueryInput,
    ) -> Result<SavedQuery> {
        self.write_gate(tx.sql(), actor).await?;
        input.validate()?;
        owner_lock(tx.sql(), actor).await?;
        let old = versioned(tx.sql(), actor, key, Some(version), true).await?;
        let input = input.clone().canonical();
        let sql_changed = canonical_line_endings(&old.sql_query) != input.sql_query.as_str();
        let origin = SqlProvenance::for_save(actor);
        let row = tx.sql().query_one(
            "UPDATE user_database_queries SET name=$4,sql_query=$5,description=$6,version=version+1,updated_at=now(),
             sql_saved_by=CASE WHEN $7 THEN $8 ELSE sql_saved_by END,
             sql_saved_at=CASE WHEN $7 THEN now() ELSE sql_saved_at END,
             sql_saved_via_ai=CASE WHEN $7 THEN $9 ELSE sql_saved_via_ai END,
             sql_saved_client=CASE WHEN $7 THEN $10 ELSE sql_saved_client END
             WHERE tenant_id=$1 AND user_id=$2 AND id=$3 RETURNING *",
            &[&actor.tenant(), &actor.user(), &old.id, &input.name.trim(), &input.sql_query, &input.description,
              &sql_changed, &origin.by, &origin.via_ai, &origin.client],
        ).await?;
        let updated = saved(&row);
        tx.record(Change {
            kind: "user_database_query".into(),
            id: old.id,
            old: old.snapshot(),
            new: updated.snapshot(),
        })
        .await?;
        Ok(updated)
    }
    pub async fn delete(
        &self,
        db: &mut Db,
        actor: &Scope,
        key: QueryKey<'_>,
        version: i64,
    ) -> Result<SavedQuery> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                actor.mutation_context("database_query.delete"),
            )
            .await?;
        let old = self.delete_in(&mut tx, actor, key, version).await?;
        tx.commit().await?;
        Ok(old)
    }
    pub(super) async fn delete_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        key: QueryKey<'_>,
        version: i64,
    ) -> Result<SavedQuery> {
        self.write_gate(tx.sql(), actor).await?;
        owner_lock(tx.sql(), actor).await?;
        let old = versioned(tx.sql(), actor, key, Some(version), true).await?;
        tx.sql()
            .execute(
                "DELETE FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
                &[&actor.tenant(), &actor.user(), &old.id],
            )
            .await?;
        tx.record(Change {
            kind: "user_database_query".into(),
            id: old.id,
            old: old.snapshot(),
            new: json!({}),
        })
        .await?;
        Ok(old)
    }
    pub async fn duplicate(
        &self,
        db: &mut Db,
        actor: &Scope,
        key: QueryKey<'_>,
    ) -> Result<SavedQuery> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                actor.mutation_context("database_query.duplicate"),
            )
            .await?;
        let result = self.duplicate_in(&mut tx, actor, key, None).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub(super) async fn duplicate_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        actor: &Scope,
        key: QueryKey<'_>,
        version: Option<i64>,
    ) -> Result<SavedQuery> {
        self.write_gate(tx.sql(), actor).await?;
        owner_lock(tx.sql(), actor).await?;
        let old = versioned(tx.sql(), actor, key, version, false).await?;
        let input = old.copy_input();
        insert(tx, actor, &input, &old.icon, old.sql_provenance.as_ref()).await
    }
    /// Runs the editor's SQL, including unsaved edits. Saved-query pagination
    /// must keep the draft instead of silently loading the stored SQL again.
    /// Never audit parameter values or append result data to `RequestInfo`.
    pub async fn execute(
        &self,
        db: &mut Db,
        actor: &Scope,
        request: ConsoleRequest<'_>,
        options: &ConsoleOptions,
        info: Option<&RequestInfo>,
    ) -> bilibi_database::Result<ConsoleAnswer> {
        let access = async {
            let client = db.get().await?;
            self.gate(&**client, actor, LIST).await
        }
        .await;
        if let Err(error) = access {
            let outcome = match error {
                Error::Forbidden => Outcome::Refused { guard: Guard::Capability, message: "The database console requires operator identity and the database query list capability.".into() },
                Error::Unauthorized => Outcome::Refused { guard: Guard::Actor, message: "The account is no longer active.".into() },
                _ => Outcome::Failed { message: error.to_string() },
            };
            let action_id = console::record_outcome(db, actor, &request, &outcome, info).await?;
            return Ok(ConsoleAnswer {
                outcome,
                result: None,
                action_id,
            });
        }
        console::execute_readonly_with_options(db, actor, request, options, info).await
    }
}
async fn owner_lock(client: &impl GenericClient, actor: &Scope) -> Result<()> {
    // Serializes slug selection and owner writes without global/advisory keys.
    client
        .query_one(
            "SELECT id FROM users WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
            &[&actor.tenant(), &actor.user()],
        )
        .await?;
    Ok(())
}
async fn fetch(
    client: &impl GenericClient,
    actor: &Scope,
    key: QueryKey<'_>,
    lock: bool,
) -> Result<SavedQuery> {
    let suffix = if lock { " FOR UPDATE" } else { "" };
    let row = match key {
        QueryKey::Id(id) => client.query_opt(&format!("SELECT * FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND id=$3{suffix}"), &[&actor.tenant(), &actor.user(), &id]).await?,
        QueryKey::Slug(slug) => client.query_opt(&format!("SELECT * FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND slug=$3{suffix}"), &[&actor.tenant(), &actor.user(), &slug]).await?,
    };
    row.as_ref()
        .map(saved)
        .ok_or_else(|| Error::NotFound.into())
}
pub(super) async fn versioned(
    client: &impl GenericClient,
    actor: &Scope,
    key: QueryKey<'_>,
    version: Option<i64>,
    lock: bool,
) -> Result<SavedQuery> {
    let query = fetch(client, actor, key, lock).await?;
    if version.is_some_and(|version| version != query.version) {
        return Err(Error::stale(query.version).into());
    }
    Ok(query)
}
async fn insert(
    tx: &mut MutationTransaction<'_>,
    actor: &Scope,
    input: &QueryInput,
    icon: &str,
    origin: Option<&SqlProvenance>,
) -> Result<SavedQuery> {
    let input = input.clone().canonical();
    let base = slug_base(&input.name);
    let mut slug = base.clone();
    let mut suffix = 2_i64;
    while tx
        .sql()
        .query_opt(
            "SELECT id FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND slug=$3",
            &[&actor.tenant(), &actor.user(), &slug],
        )
        .await?
        .is_some()
    {
        slug = format!("{base}-{suffix}");
        suffix += 1;
    }
    let by = origin.map(|origin| origin.by);
    let at = origin.and_then(|origin| origin.at);
    let via_ai = origin.is_some_and(|origin| origin.via_ai);
    let client = origin.and_then(|origin| origin.client.as_deref());
    let row = tx.sql().query_one(
        "INSERT INTO user_database_queries(tenant_id,user_id,name,slug,sql_query,description,icon,
             sql_saved_by,sql_saved_at,sql_saved_via_ai,sql_saved_client)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,CASE WHEN $8::bigint IS NOT NULL THEN coalesce($9,now()) END,$10,$11) RETURNING *",
        &[&actor.tenant(), &actor.user(), &input.name.trim(), &slug, &input.sql_query, &input.description, &icon,
          &by, &at, &via_ai, &client],
    ).await?;
    let result = saved(&row);
    tx.record(Change {
        kind: "user_database_query".into(),
        id: result.id,
        old: json!({}),
        new: result.snapshot(),
    })
    .await?;
    Ok(result)
}
fn slug_base(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "query".into()
    } else {
        slug.to_owned()
    }
}
