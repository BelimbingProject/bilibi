//! The History of the activity pages.
use crate::{store, web::SERVICE, RECORD};
use bilibi_authz::history::{Editors, RecordEditors, Shows};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};

bilibi_authz::page_history!(
    "core/activity",
    SERVICE,
    ["detail"],
    Shows::Record {
        kinds: &[RECORD],
        id: "id",
        editors: Editors::Owner(&Whose),
    }
);
bilibi_authz::page_history!(
    "core/activity",
    SERVICE,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/activity",
    SERVICE,
    ["feed"],
    Shows::None("A person's own calendar links and choices, which nobody else sees.")
);

bilibi_authz::history_names!("core/activity", [RECORD], [("created_by", "users")]);

/// Whoever may change the activity: its creator, its assignee, or a person
/// whose permission reaches it.
struct Whose;
impl RecordEditors for Whose {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(false);
            };
            let client = db.get().await?;
            match store::get(&**client, scope, id).await {
                Ok(activity) => store::may_edit(&**client, scope, &activity).await,
                Err(Error::Forbidden | Error::NotFound) => Ok(false),
                Err(error) => Err(error),
            }
        })
    }
}
