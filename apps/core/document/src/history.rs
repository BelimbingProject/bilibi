//! The History of the document pages.
use crate::{store, web::SERVICE, MANAGE, RECORD};
use bilibi_authz::history::{holds_any, Editors, RecordEditors, Shows};
use bilibi_database::Db;
use bilibi_tenancy::{ProofFuture, Scope};

bilibi_authz::page_history!(
    "core/document",
    SERVICE,
    ["detail"],
    Shows::Record {
        kinds: &[RECORD],
        id: "id",
        editors: Editors::Owner(&Managers),
    }
);
bilibi_authz::page_history!(
    "core/document",
    SERVICE,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);

bilibi_authz::history_names!(
    "core/document",
    [RECORD],
    [
        ("related_document_id", "documents"),
        ("expiry_activity_id", "activities"),
    ]
);

/// Whoever may manage documents and was given this one to manage.
struct Managers;
impl RecordEditors for Managers {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(false);
            };
            if !holds_any(db, scope, &[MANAGE]).await? {
                return Ok(false);
            }
            let client = db.get().await?;
            store::permission(&**client, scope, id, "manage").await
        })
    }
}
