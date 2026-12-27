//! The account and company-access panels Core User contributes to other
//! owners' pages (`user.company-desks`, `user.user-desks`, `user.company-sso`,
//! `user.person-accounts`, `user.dashboard-users` and `user.dashboard-people`):
//! the host page renders each by its embed id and never names this module.
use bilibi_database::Db;
mod dashboard;
mod desks;
mod desks_all;
mod desks_dialog;
mod person;
mod sso;

pub(crate) use dashboard::{MissingDesks, People, Stats};
pub(crate) use desks::{escape_like, Desks, COMPANY_DESKS_TARGET};
pub(crate) use person::PersonAccounts;
pub(crate) use sso::CompanySso;

use crate::web::Pages;
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_security::Scope;
use bilibi_ui::{Badge, BadgeKind, Html};
use std::time::SystemTime;
use tokio_postgres::GenericClient;

/// One listed account, the fields a panel shows.
#[derive(Clone, Debug)]
pub(crate) struct Listed {
    pub id: i64,
    pub name: String,
    pub email: String,
    pub email_verified_at: Option<SystemTime>,
    pub company_id: Option<i64>,
    pub company_name: Option<String>,
}
impl Listed {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get(0),
            name: row.get(1),
            email: row.get(2),
            email_verified_at: row.get(3),
            company_id: row.get(4),
            company_name: row.get(5),
        }
    }
    pub fn key(&self) -> String {
        self.id.to_string()
    }
}

/// One listed account on a Contact panel, carrying the version for link writes.
#[derive(Clone, Debug)]
pub(crate) struct PersonAccount {
    pub account: Listed,
    pub version: i64,
}
impl PersonAccount {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            account: Listed::from_row(row),
            version: row.get(6),
        }
    }
    pub fn key(&self) -> String {
        self.account.key()
    }
}

const COLUMNS: &str = "u.id, u.name, COALESCE(u.work_email,i.email), CASE WHEN u.work_email IS NULL THEN i.email_verified_at WHEN lower(u.work_email)=u.recovery_email THEN u.recovery_verified_at END, NULL::bigint, CASE WHEN u.all_desks THEN 'All desks' ELSE (SELECT string_agg(c.name || CASE WHEN c.status='archived' THEN ' (archived)' ELSE '' END,', ' ORDER BY c.name) FROM user_desks d JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id WHERE d.tenant_id=u.tenant_id AND d.user_id=u.id AND c.deleted_at IS NULL) END, u.version";
const FROM: &str = "FROM users u JOIN user_identities i ON i.id=u.identity_id";

/// The live accounts that name one Person of the tenant, by id.
pub(crate) async fn person_accounts(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    person: i64,
) -> Result<Vec<PersonAccount>> {
    let rows = client
        .query(
            &format!("SELECT {COLUMNS} {FROM} WHERE u.tenant_id = $1 AND u.person_id = $2 AND u.kind = 'staff' AND u.deleted_at IS NULL ORDER BY u.id"),
            &[&scope.tenant(), &person],
        )
        .await?;
    Ok(rows.iter().map(PersonAccount::from_row).collect())
}

/// The live accounts of the tenant that name no Person yet, by name: what a
/// Person page may link. Bounded, as a select is.
pub(crate) async fn unlinked_accounts(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Vec<PersonAccount>> {
    let rows = client
        .query(
            &format!("SELECT {COLUMNS} {FROM} WHERE u.tenant_id = $1 AND u.person_id IS NULL AND u.kind = 'staff' AND u.deleted_at IS NULL ORDER BY lower(u.name), u.id LIMIT 200"),
            &[&scope.tenant()],
        )
        .await?;
    Ok(rows.iter().map(PersonAccount::from_row).collect())
}

/// Account counts and the first five accounts that have a desk in one of
/// `companies`, in one statement. A person with desks in several of them is
/// one row; the company column names those desks.
pub(crate) struct Summary {
    pub total: i64,
    pub verified: i64,
    pub users: Vec<Listed>,
}
pub(crate) async fn summary(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    companies: &[i64],
) -> Result<Summary> {
    let rows = client
        .query(
            "SELECT u.id,u.name,COALESCE(u.work_email,i.email),CASE WHEN u.work_email IS NULL THEN i.email_verified_at WHEN lower(u.work_email)=u.recovery_email THEN u.recovery_verified_at END,NULL::bigint,CASE WHEN u.all_desks THEN 'All desks' ELSE (SELECT string_agg(c.name,', ' ORDER BY c.name) FROM user_desks d JOIN companies c ON c.tenant_id=d.tenant_id AND c.id=d.company_id AND c.deleted_at IS NULL WHERE d.tenant_id=u.tenant_id AND d.user_id=u.id AND d.company_id=ANY($2)) END,count(*) OVER () AS total,count(CASE WHEN u.work_email IS NULL THEN i.email_verified_at WHEN lower(u.work_email)=u.recovery_email THEN u.recovery_verified_at END) OVER () AS verified FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.kind='staff' AND u.deleted_at IS NULL AND ((u.all_desks AND EXISTS (SELECT 1 FROM companies c WHERE c.tenant_id=u.tenant_id AND c.id=ANY($2) AND c.deleted_at IS NULL AND c.status<>'archived')) OR EXISTS (SELECT 1 FROM user_desks d WHERE d.tenant_id=u.tenant_id AND d.user_id=u.id AND d.company_id=ANY($2))) ORDER BY u.id LIMIT 5",
            &[&scope.tenant(), &companies],
        )
        .await?;
    let (total, verified) = rows
        .first()
        .map(|row| (row.get::<_, i64>(6), row.get::<_, i64>(7)))
        .unwrap_or_default();
    Ok(Summary {
        total,
        verified,
        users: rows.iter().map(Listed::from_row).collect(),
    })
}

pub(crate) fn render(template: &impl Template) -> Result<Html> {
    Html::render(template).map_err(|_| Error::Internal)
}
pub(crate) fn event(event: &serde_json::Value) -> Result<&str> {
    event
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or(Error::Invalid)
}
/// The verified/unverified badge of the panels' "Email verified" column.
pub(crate) fn verified_badge(account: &Listed) -> Result<Html> {
    let verified = account.email_verified_at.is_some();
    render(&Badge {
        kind: if verified {
            BadgeKind::Success
        } else {
            BadgeKind::Warning
        },
        dot: true,
        class: "",
        body: Html::text(if verified { "verified" } else { "unverified" }),
    })
}
#[derive(Template)]
#[template(
    source = r#"<span class="font-medium">{{ text }}</span>"#,
    ext = "html"
)]
pub(crate) struct Strong<'a> {
    pub text: &'a str,
}
#[derive(Template)]
#[template(
    source = r#"<span class="text-ink-muted">{{ text }}</span>"#,
    ext = "html"
)]
pub(crate) struct Muted<'a> {
    pub text: &'a str,
}

impl Pages {
    /// The embed's capability, proven again for every read behind a panel.
    pub(crate) async fn require(&self, db: &Db, scope: &Scope, key: &str) -> Result<()> {
        let client = db.get().await?;
        bilibi_authz::authorize_key(&**client, scope, key).await
    }
}
