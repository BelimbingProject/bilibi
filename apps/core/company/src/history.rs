//! The History of the company pages.
use crate::{organisation, web::relationships, UPDATE};
use bilibi_authz::history::{
    holds_any, Editors, HistoryOwner, HistorySet, Reader, RecordEditors, Shows, Trail, TrailSet,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::{ProofFuture, Scope};
use std::collections::BTreeMap;

const PAGES: &str = "core/company.pages";

bilibi_authz::page_history!(
    "core/company",
    PAGES,
    ["detail"],
    Shows::Record {
        kinds: &["company"],
        id: "id",
        editors: Editors::Owner(&Keepers),
    }
);
bilibi_authz::page_history!(
    "core/company",
    PAGES,
    ["departments"],
    Shows::Owner {
        owner: &Departments,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/company",
    PAGES,
    ["legal_entity_types"],
    Shows::Sets(&[HistorySet::new(
        "company.legal_entity_type",
        "Legal entity type",
        &["name"],
        &[UPDATE]
    )])
);
bilibi_authz::page_history!(
    "core/company",
    PAGES,
    ["department_types"],
    Shows::Sets(&[HistorySet::new(
        "company.department_type",
        "Department type",
        &["name"],
        &[UPDATE]
    )])
);
bilibi_authz::page_history!(
    "core/company",
    relationships::SERVICE,
    ["roles"],
    Shows::Sets(&[HistorySet::new(
        "company.relationship_role",
        "Relationship type",
        &["name"],
        &[UPDATE]
    )])
);
bilibi_authz::page_history!(
    "core/company",
    relationships::SERVICE,
    ["company"],
    Shows::Owner {
        owner: &Relationships,
        query: &[]
    }
);
bilibi_authz::page_history!(
    "core/company",
    PAGES,
    ["list"],
    Shows::None("Each row opens a page with its own History.")
);
bilibi_authz::page_history!(
    "core/company",
    PAGES,
    ["create", "platform_operator_setup"],
    Shows::None("The company does not exist or is chosen here once; its own page has the History.")
);

bilibi_authz::history_names!(
    "core/company",
    ["company"],
    [
        ("parent_id", "companies"),
        ("legal_entity_type_id", "company_legal_entity_types"),
    ]
);
bilibi_authz::history_names!(
    "core/company",
    ["company.department"],
    [("department_type_id", "company_department_types")]
);
bilibi_authz::history_names!(
    "core/company",
    ["company.relationship"],
    [
        ("source_organisation_id", "companies"),
        ("role_id", "company_relationship_roles"),
    ]
);

/// Whether the reader may change this company's record: the update permission,
/// and a desk there or the right that covers a customer or vendor (ADR 19).
async fn may_edit(db: &Db, scope: &Scope, id: i64) -> Result<bool> {
    if !holds_any(db, scope, &[UPDATE]).await? {
        return Ok(false);
    }
    let client = db.get().await?;
    if client
        .query_opt(
            "SELECT 1 FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &id],
        )
        .await?
        .is_none()
    {
        return Ok(false);
    }
    match crate::setup::admit(&**client, scope, id).await {
        Ok(()) => organisation::may_change_record(&**client, scope, id).await,
        Err(Error::Forbidden) => Ok(false),
        Err(error) => Err(error),
    }
}

struct Keepers;
impl RecordEditors for Keepers {
    fn may_edit<'a>(&'a self, db: &'a Db, scope: &'a Scope, id: &'a str) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(false);
            };
            may_edit(db, scope, id).await
        })
    }
}

/// The company the address names, when this reader may see its changes.
async fn opened(
    db: &Db,
    scope: &Scope,
    address: &BTreeMap<String, String>,
    reader: Reader,
) -> Result<Option<i64>> {
    let Some(id) = address.get("id").and_then(|id| id.parse().ok()) else {
        return Ok(None);
    };
    Ok((reader == Reader::Auditor || may_edit(db, scope, id).await?).then_some(id))
}

/// A company's departments, each headed by its type.
struct Departments;
impl HistoryOwner for Departments {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(company) = opened(db, scope, address, reader).await? else {
                return Ok(None);
            };
            let client = db.get().await?;
            let mut sets: Vec<TrailSet> = client
                .query(
                    "SELECT d.id,t.name FROM company_departments d \
                     JOIN company_department_types t ON t.id=d.department_type_id \
                     WHERE d.tenant_id=$1 AND d.company_id=$2",
                    &[&scope.tenant(), &company],
                )
                .await?
                .iter()
                .map(|row| {
                    TrailSet::new("company.department", row.get::<_, String>(1), &[])
                        .of(row.get::<_, i64>(0))
                })
                .collect();
            // A removed department has no row left to take a name from.
            sets.push(
                TrailSet::new("company.department", "Department", &[])
                    .holding("company_id", company),
            );
            Ok(Trail::sets(sets))
        })
    }
}

/// A company's relationships, each headed by the other party and the role.
struct Relationships;
impl HistoryOwner for Relationships {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let Some(company) = opened(db, scope, address, reader).await? else {
                return Ok(None);
            };
            let client = db.get().await?;
            let mut sets: Vec<TrailSet> = client
                .query(
                    "SELECT r.id,k.name,r.source_organisation_id=$2 FROM company_relationships r \
                     JOIN company_relationship_roles k ON k.tenant_id=r.tenant_id AND k.id=r.role_id \
                     WHERE r.tenant_id=$1 AND (r.source_organisation_id=$2 OR r.target_organisation_id=$2)",
                    &[&scope.tenant(), &company],
                )
                .await?
                .iter()
                .map(|row| {
                    let other: &[&str] = if row.get(2) {
                        &["target"]
                    } else {
                        &["source_organisation_id"]
                    };
                    TrailSet::new("company.relationship", row.get::<_, String>(1), other)
                        .of(row.get::<_, i64>(0))
                })
                .collect();
            // A company without one yet still has the History, and a removed
            // relationship keeps its own.
            sets.push(
                TrailSet::new("company.relationship", "Relationship", &["target"])
                    .holding("source_organisation_id", company),
            );
            Ok(Some(Trail::listing(sets)))
        })
    }
}
