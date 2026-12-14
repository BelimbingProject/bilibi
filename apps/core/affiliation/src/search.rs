//! Contact search sublines (`base/search`): contributes each contact's current
//! company and role (`Company · Role`) to `persons` search hits without
//! `core/person` depending on `core/affiliation` or `core/company`.
use crate::contributions::{LIST, VIEW};
use bilibi_authz::{authorize_proof, restrictions_for};
use bilibi_database::Error;
use bilibi_search::{Subline, SublineFuture, SublinePart, SublineProvider};
use bilibi_tenancy::Scope;
use std::collections::HashMap;
use tokio_postgres::Transaction;

struct AffiliationSublines;

impl SublineProvider for AffiliationSublines {
    fn resolve<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> SublineFuture<'a> {
        Box::pin(async move {
            let mut by_id: HashMap<i64, Vec<&str>> = HashMap::new();
            for raw in ids {
                if let Ok(id) = raw.parse::<i64>() {
                    if id > 0 {
                        by_id.entry(id).or_default().push(raw.as_str());
                    }
                }
            }
            if by_id.is_empty() {
                return Ok(HashMap::new());
            }
            for capability in [LIST, VIEW] {
                match authorize_proof(tx, scope, capability).await {
                    Ok(()) => {}
                    Err(Error::Forbidden) => return Ok(HashMap::new()),
                    Err(error) => return Err(error),
                }
            }
            let title_restricted = restrictions_for(tx, scope, "person_affiliations")
                .await?
                .contains("title");
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            // Current means linked and within inclusive UTC calendar dates, as
            // in the Contacts Grid link. Erased contacts and soft-deleted
            // companies are excluded; company names are never read here and
            // are resolved per reader through `base/records`.
            let rows = tx
                .query(
                    "SELECT DISTINCT ON (a.person_id) \
                        a.person_id, a.organisation_id, a.title \
                     FROM person_affiliations a \
                     JOIN persons p \
                       ON p.tenant_id = a.tenant_id \
                      AND p.id = a.person_id \
                      AND p.erased_at IS NULL \
                     JOIN companies c \
                       ON c.tenant_id = a.tenant_id \
                      AND c.id = a.organisation_id \
                      AND c.deleted_at IS NULL \
                     WHERE a.tenant_id = $1 \
                       AND a.person_id = ANY($2) \
                       AND a.unlinked_at IS NULL \
                       AND (a.effective_from IS NULL OR a.effective_from <= (CURRENT_TIMESTAMP AT TIME ZONE 'UTC')::date) \
                       AND (a.effective_to IS NULL OR a.effective_to >= (CURRENT_TIMESTAMP AT TIME ZONE 'UTC')::date) \
                     ORDER BY \
                       a.person_id, \
                       (c.status = 'archived') ASC, \
                       COALESCE(a.effective_from, (a.created_at AT TIME ZONE 'UTC')::date) DESC, \
                       a.id DESC",
                    &[&scope.tenant(), &wanted],
                )
                .await?;
            let mut result = HashMap::new();
            for row in rows {
                let person_id: i64 = row.get(0);
                let organisation_id: i64 = row.get(1);
                let title: Option<String> = row.get(2);
                let mut parts = vec![SublinePart::record("company", organisation_id.to_string())];
                if !title_restricted {
                    if let Some(title) = title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                        parts.push(SublinePart::text(title));
                    }
                }
                if let Some(raws) = by_id.get(&person_id) {
                    for raw in raws {
                        result.insert((*raw).to_owned(), parts.clone());
                    }
                }
            }
            Ok(result)
        })
    }
}

static PROVIDER: AffiliationSublines = AffiliationSublines;
static SEARCH_SUBLINE: Subline = Subline::new("persons", &PROVIDER);
bilibi_search::contribute_subline!(
    "core/affiliation",
    "core/affiliation.person_search_subline",
    &SEARCH_SUBLINE
);
