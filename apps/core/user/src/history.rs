//! The History of the account pages.
use crate::{administration, database_queries, UPDATE};
use bilibi_authz::history::{holds_any, HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

const PAGES: &str = "core/user.pages";
const PERSONAL: &str = "A person's own account, which nobody else sees or changes here.";

bilibi_authz::page_history!(
    "core/user",
    PAGES,
    ["detail"],
    Shows::Owner {
        owner: &Account,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/user",
    PAGES,
    ["invite"],
    Shows::None("The record does not exist until the form is saved.")
);
bilibi_authz::page_history!(
    "core/user",
    PAGES,
    [
        "appearance",
        "confirm_access",
        "notification_settings",
        "notifications",
        "ownership",
        "password",
        "setup_two_factor",
        "two_factor"
    ],
    Shows::None(PERSONAL)
);
bilibi_authz::page_history!(
    "core/user",
    "core/user.profile",
    ["profile"],
    Shows::None(PERSONAL)
);
bilibi_authz::page_history!(
    "core/user",
    administration::SERVICE,
    ["index"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/user",
    "core/user.query-pages",
    ["index"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/user",
    "core/user.query-pages",
    ["detail"],
    Shows::Owner {
        owner: &Query,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/user",
    "core/user.sso-pages",
    ["settings", "confirm"],
    Shows::None("A person's own sign-in links, which nobody else sees or changes here.")
);
bilibi_authz::page_history!(
    "core/user",
    "core/user.sso-pages",
    ["manage"],
    Shows::Owner {
        owner: &SingleSignOn,
        query: &[]
    }
);

/// A staff account, for whoever its own writes let change it: never an account
/// that holds more than an administrator may touch.
struct Account;
impl HistoryOwner for Account {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(id) = address.get("id").and_then(|id| id.parse::<i64>().ok()) else {
                return Ok(None);
            };
            let trail = Trail::record(&["user"], id.to_string());
            if reader == Reader::Auditor {
                return Ok(Some(trail));
            }
            if !holds_any(db, scope, &[UPDATE]).await? {
                return Ok(None);
            }
            let client = db.get().await?;
            if crate::identity::read_account(&**client, scope, id, false)
                .await?
                .is_none()
                || bilibi_authz::holds_owner_authority(&**client, scope, id).await?
            {
                return Ok(None);
            }
            // The page never shows the person's recovery address.
            Ok(Some(trail.hiding(&["recovery_email"])))
        })
    }
}

/// A saved query belongs to the person who saved it, and the page is the
/// platform operator's.
struct Query;
impl HistoryOwner for Query {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        _reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(slug) = address.get("slug") else {
                return Ok(None);
            };
            if !holds_any(db, scope, &[database_queries::EDIT]).await? {
                return Ok(None);
            }
            let client = db.get().await?;
            match bilibi_tenancy::prove_operator(&**client, scope).await {
                Ok(_) => {}
                Err(Error::Forbidden | Error::Unauthorized) => return Ok(None),
                Err(error) => return Err(error),
            }
            let found = client
                .query_opt(
                    "SELECT id FROM user_database_queries WHERE tenant_id=$1 AND user_id=$2 AND slug=$3",
                    &[&scope.tenant(), &scope.user(), slug],
                )
                .await?;
            Ok(found.map(|row| {
                Trail::record(&["user_database_query"], row.get::<_, i64>(0).to_string())
            }))
        })
    }
}

/// A company's sign-in connections, for whoever may set up its sign-in.
struct SingleSignOn;
impl HistoryOwner for SingleSignOn {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(company) = address.get("id").and_then(|id| id.parse::<i64>().ok()) else {
                return Ok(None);
            };
            let client = db.get().await?;
            if reader == Reader::Editor {
                match crate::account_agent::users()
                    .map_err(|_| Error::Internal)?
                    .sso_company(&**client, scope, company)
                    .await
                {
                    Ok(_) => {}
                    Err(Error::Forbidden | Error::NotFound | Error::Invalid) => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
            // A company without a connection yet still has the History.
            Ok(Some(Trail::listing(
                client
                    .query(
                        "SELECT id FROM user_identity_providers WHERE tenant_id=$1 AND company_id=$2",
                        &[&scope.tenant(), &company],
                    )
                    .await?
                    .iter()
                    .map(|row| {
                        TrailSet::new("user.identity_provider", "Sign-in connection", &[])
                            .of(row.get::<_, i64>(0))
                    })
                    .collect(),
            )))
        })
    }
}
