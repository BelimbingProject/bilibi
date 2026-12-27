//! The tenant's staff and their desks, one row per desk and one for each staff
//! account without one. `core.user.desk.list` reads this query.
use crate::{contributions::VIEW, desks::LIVE_DESKS, panels::escape_like};
use bilibi_agent_api::{
    json::{Data, Output, Page},
    OperationClient, OperationFuture, ReadHandler,
};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Staff accounts with a sign-in. `$1` is the tenant.
pub(crate) const ACCOUNTS: &str = "FROM users u \
     JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
     WHERE u.tenant_id = $1 AND u.kind = 'staff' AND u.deleted_at IS NULL \
       AND u.status IN ('active', 'disabled')";

/// One row: either a live desk or a staff account without one
/// (`company == None`).
pub(crate) struct StaffDeskRow {
    pub user: i64,
    pub display_name: String,
    pub email: String,
    pub company: Option<i64>,
    pub company_name: Option<String>,
    pub company_archived: bool,
    pub all_desks: bool,
}

impl StaffDeskRow {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            user: row.get(0),
            display_name: row.get(1),
            email: row.get::<_, Option<String>>(2).unwrap_or_default(),
            company: row.get(3),
            company_name: row.get(4),
            company_archived: row.get(5),
            all_desks: row.get(6),
        }
    }

    fn json(&self) -> Value {
        json!({
            "user_id": self.user,
            "name": self.display_name,
            "email": self.email,
            "company_id": self.company,
            "company_name": self.company_name,
            "company_archived": self.company_archived,
            "all_desks": self.all_desks,
        })
    }
}

struct DeskQuery<'a> {
    search: &'a str,
    /// Staff with effective desk membership at this operating company.
    company: Option<i64>,
    limit: i64,
    offset: i64,
}

/// One page of the tenant's staff and desks, and how many rows match in all.
/// The caller has checked `admin.user.view`; the tenant is `scope`'s. A page
/// past the end is empty and still reports the total.
async fn search(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    query: &DeskQuery<'_>,
) -> Result<(Vec<StaffDeskRow>, i64)> {
    if let Some(company) = query.company {
        if bilibi_company::operating_standing(client, scope, company).await?
            != bilibi_company::OperatingStanding::Operating
        {
            return Ok((Vec::new(), 0));
        }
    }
    let pattern = (!query.search.is_empty()).then(|| format!("%{}%", escape_like(query.search)));
    let order = "lower(display_name) ASC, lower(COALESCE(company_name, '')) ASC, sort_id ASC";
    let matching = format!(
        "WITH selected_company AS ( \
             SELECT name FROM companies WHERE tenant_id=$1 AND id=$3::bigint \
               AND deleted_at IS NULL AND status<>'archived' \
         ), unified AS ( \
             SELECT d.user_id AS user_id, d.user_name AS display_name, \
                    COALESCE(u.work_email, i.email) AS email, d.company_id AS company_id, \
                    d.company_name AS company_name, \
                    (c.status = 'archived') AS company_archived, u.all_desks AS all_desks, d.id AS sort_id \
             FROM {LIVE_DESKS} d \
             JOIN users u ON u.tenant_id = d.tenant_id AND u.id = d.user_id \
             JOIN user_identities i ON i.id = u.identity_id AND i.deleted_at IS NULL \
             JOIN companies c ON c.tenant_id = d.tenant_id AND c.id = d.company_id \
             WHERE d.tenant_id = $1 AND ($3::bigint IS NULL OR d.company_id = $3) \
             UNION ALL \
             SELECT u.id AS user_id, u.name AS display_name, \
                    COALESCE(u.work_email, i.email) AS email, NULL::bigint AS company_id, \
                    NULL::text AS company_name, \
                    false AS company_archived, u.all_desks AS all_desks, u.id AS sort_id \
             {ACCOUNTS} \
               AND ($3 IS NULL OR (u.all_desks AND EXISTS (SELECT 1 FROM selected_company))) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM {LIVE_DESKS} d \
                   WHERE d.tenant_id = u.tenant_id AND d.user_id = u.id AND ($3 IS NULL OR d.company_id = $3)) \
         ), matching AS ( \
             SELECT * FROM unified \
             WHERE ($2::text IS NULL OR display_name ILIKE $2 OR email ILIKE $2 \
                    OR company_name ILIKE $2 OR (all_desks AND 'All desks' ILIKE $2) \
                    OR (all_desks AND company_name IS NULL AND (SELECT name FROM selected_company) ILIKE $2) \
                    OR (company_name IS NULL AND NOT all_desks AND 'No desk' ILIKE $2)) \
         )"
    );
    let rows = client
        .query(
            &format!(
                "{matching} SELECT user_id, display_name, email, company_id, company_name, \
                        company_archived, all_desks, count(*) OVER () AS total \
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
    json!({"type":"array","items":{"type":"object","description":"One desk: user_id, name, email, company_id, company_name, company_archived and all_desks. A staff account with no explicit desk is one row whose company_id and company_name are null (all_desks is true when they have access to every operating company)."}})
}
