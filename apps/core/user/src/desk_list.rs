//! The tenant's staff and their desks, one row per desk and one for each staff
//! account without one. `/tenant` and `core.user.desk.list` read this same
//! query, so a person and their AI see the same desks.
use crate::{contributions::VIEW, desks::LIVE_DESKS, panels::escape_like};
use bilibi_agent_api::{
    json::{Data, Output, Page},
    OperationClient, OperationFuture, ReadHandler,
};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Staff accounts with a sign-in, and their live Person (`p`) when linked.
/// `$1` is the tenant.
pub(crate) const ACCOUNTS: &str = "FROM users u \
     JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
     LEFT JOIN persons p ON p.tenant_id = u.tenant_id AND p.id = u.person_id AND p.retired_at IS NULL \
     WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
       AND u.status IN ('active', 'disabled')";

/// One row: either a live desk or a staff account without one
/// (`company == None`).
pub(crate) struct StaffDeskRow {
    pub user: Option<i64>,
    pub person: Option<i64>,
    pub display_name: String,
    pub email: String,
    pub company: Option<i64>,
    pub company_name: Option<String>,
    pub company_archived: bool,
}

impl StaffDeskRow {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            person: row.get(0),
            display_name: row.get(1),
            email: row.get::<_, Option<String>>(2).unwrap_or_default(),
            company: row.get(3),
            company_name: row.get(4),
            user: row.get(5),
            company_archived: row.get(6),
        }
    }

    pub fn key(&self) -> String {
        match (self.person, self.company, self.user) {
            (Some(person), Some(company), _) => format!("{person}-{company}"),
            (_, _, Some(user)) => format!("u-{user}"),
            (Some(person), None, None) => format!("p-{person}"),
            (None, None, None) => "0".into(),
            (None, Some(company), None) => format!("c-{company}"),
        }
    }

    fn json(&self) -> Value {
        json!({
            "user_id": self.user,
            "person_id": self.person,
            "name": self.display_name,
            "email": self.email,
            "company_id": self.company,
            "company_name": self.company_name,
            "company_archived": self.company_archived,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum Sort {
    #[default]
    Person,
    Email,
    Company,
}

#[derive(Default)]
pub(crate) struct DeskQuery<'a> {
    pub search: &'a str,
    /// Only the desks at this company, without the staff who have none.
    pub company: Option<i64>,
    pub sort: Sort,
    pub descending: bool,
    pub limit: i64,
    pub offset: i64,
}

/// One page of the tenant's staff and desks, and how many rows match in all.
/// The caller has checked `admin.user.view`; the tenant is `scope`'s. A page
/// past the end is empty and still reports the total.
pub(crate) async fn search(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    query: &DeskQuery<'_>,
) -> Result<(Vec<StaffDeskRow>, i64)> {
    let pattern = (!query.search.is_empty()).then(|| format!("%{}%", escape_like(query.search)));
    let order = match (query.sort, query.descending) {
        (Sort::Email, false) => "lower(email) ASC, lower(display_name) ASC, sort_id ASC",
        (Sort::Email, true) => "lower(email) DESC, lower(display_name) DESC, sort_id DESC",
        (Sort::Company, false) => {
            "company_name IS NULL ASC, lower(COALESCE(company_name, '')) ASC, lower(display_name) ASC, sort_id ASC"
        }
        (Sort::Company, true) => {
            "company_name IS NULL DESC, lower(COALESCE(company_name, '')) DESC, lower(display_name) DESC, sort_id DESC"
        }
        (Sort::Person, true) => {
            "lower(display_name) DESC, lower(COALESCE(company_name, '')) DESC, sort_id DESC"
        }
        (Sort::Person, false) => {
            "lower(display_name) ASC, lower(COALESCE(company_name, '')) ASC, sort_id ASC"
        }
    };
    let matching = format!(
        "WITH unified AS ( \
             SELECT d.person_id AS person_id, d.person_name AS display_name, \
                    COALESCE(staff.email, '') AS email, d.company_id AS company_id, \
                    d.company_name AS company_name, staff.user_id AS user_id, \
                    (c.status = 'archived') AS company_archived, d.id AS sort_id \
             FROM {LIVE_DESKS} d \
             JOIN companies c ON c.tenant_id = d.tenant_id AND c.id = d.company_id \
             LEFT JOIN LATERAL ( \
                 SELECT u.id AS user_id, i.email AS email \
                 FROM users u \
                 JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
                 WHERE u.tenant_id = d.tenant_id AND u.person_id = d.person_id \
                   AND u.kind = 'staff' AND u.deleted_at IS NULL \
                 ORDER BY u.id LIMIT 1 \
             ) staff ON true \
             WHERE d.tenant_id = $1 \
             UNION ALL \
             SELECT p.id AS person_id, COALESCE(p.name, u.name) AS display_name, \
                    i.email AS email, NULL::bigint AS company_id, \
                    NULL::text AS company_name, u.id AS user_id, \
                    false AS company_archived, u.id AS sort_id \
             {ACCOUNTS} \
               AND (u.person_id IS NULL OR NOT EXISTS ( \
                   SELECT 1 FROM {LIVE_DESKS} d \
                   WHERE d.tenant_id = u.tenant_id AND d.person_id = u.person_id)) \
         ), matching AS ( \
             SELECT * FROM unified \
             WHERE ($2::text IS NULL OR display_name ILIKE $2 OR email ILIKE $2 \
                    OR COALESCE(company_name, 'No desk') ILIKE $2) \
               AND ($3::bigint IS NULL OR company_id = $3) \
         )"
    );
    let rows = client
        .query(
            &format!(
                "{matching} SELECT person_id, display_name, email, company_id, company_name, \
                        user_id, company_archived, count(*) OVER () AS total \
                 FROM matching ORDER BY {order} LIMIT $4 OFFSET $5"
            ),
            &[
                &scope.tenant(),
                &pattern,
                &query.company,
                &query.limit,
                &query.offset,
            ],
        )
        .await?;
    let total = match rows.first() {
        Some(row) => row.get(7),
        None if query.offset > 0 => client
            .query_one(
                &format!("{matching} SELECT count(*) FROM matching"),
                &[&scope.tenant(), &pattern, &query.company],
            )
            .await?
            .get(0),
        None => 0,
    };
    Ok((rows.iter().map(StaffDeskRow::from_row).collect(), total))
}

/// `core.user.desk.list`.
pub(crate) struct List;
impl List {
    async fn read(
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        input: &Value,
    ) -> Result<Output> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        let page = input["page"].as_i64().unwrap_or(1);
        let page_size = input["page_size"].as_i64().unwrap_or(50);
        if !(1..=1_000_000).contains(&page) || !(1..=100).contains(&page_size) {
            return Err(Error::Invalid);
        }
        let (rows, total) = search(
            client,
            scope,
            &DeskQuery {
                search: input["search"].as_str().unwrap_or_default().trim(),
                company: input["company_id"].as_i64(),
                limit: page_size,
                offset: (page - 1) * page_size,
                ..DeskQuery::default()
            },
        )
        .await?;
        Ok(Output::Page(Page {
            entries: Data::Json(rows.iter().map(StaffDeskRow::json).collect()),
            page: page as u64,
            page_size: page_size as u64,
            total: total as u64,
        }))
    }
}
impl ReadHandler for List {
    fn owner(&self) -> &'static str {
        "core/user"
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            Ok(match client.transaction() {
                Some(tx) => Self::read(tx, scope, input).await?,
                None => Self::read(client.sql_client().await?, scope, input).await?,
            })
        })
    }
}

pub(crate) fn list_schema() -> Value {
    json!({"type":"object","properties":{
        "company_id":{"type":"integer","minimum":1,"description":"Only the desks at this company. Staff without a desk are left out."},
        "search":{"type":"string","maxLength":200,"description":"Part of a name, sign-in email or company name. \"No desk\" finds staff without one."},
        "page":{"type":"integer","minimum":1,"maximum":1_000_000},
        "page_size":{"type":"integer","minimum":1,"maximum":100,"description":"Default 50."}
    }})
}
pub(crate) fn list_output() -> Value {
    json!({"type":"array","items":{"type":"object","description":"One desk: user_id, person_id, name, email, company_id, company_name and company_archived. A staff account without a desk is one row whose company_id and company_name are null; its person_id is null too until it has a contact record."}})
}
