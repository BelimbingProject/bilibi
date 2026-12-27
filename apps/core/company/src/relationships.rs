//! Directed, dated links from a company to an Organisation or a Person
//! (`apps/core/party/CONTRACT.md`, `core.company.relationship`).
//! `source → target: vendor` means the target supplies the source. A link
//! grants no capability or login. Different roles may overlap for one pair
//! and one role may have separate dated intervals; only an exact duplicate
//! (same source, target, role and start) is refused. Ending sets the last
//! effective day and unlinking retains the row as history; nothing cascades.
//!
//! Every write locks the source company and an organisation target in
//! ascending id order (`eligibility::lock_account_company`) before the link
//! row, so an archive on either side serializes with it; a person target is
//! proven live through Tenancy's sealed `PartyProofs`, never by its number.
use crate::{
    contributions::{CUSTOMERS, TENANT_WIDE, UPDATE, VENDORS, VIEW},
    eligibility::lock_account_company,
    organisation::{self, authorize_record_target},
    reference_types::Outcome,
    relationship_roles::{self, RelationshipRole},
    FieldError, WriteError,
};
use bilibi_authz::{authorize_key, decide_proof, holds_proof};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_party::{
    CalendarDate, EffectiveDates, OrganisationId, PartyId, PersonId, RelationshipId,
    RelationshipInput, RelationshipRoleId,
};
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::{PartyProofs, ProofClient, Scope};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashMap, time::SystemTime};
use tokio_postgres::{GenericClient, Row};

const COLUMNS: &str = "r.id,r.source_organisation_id,r.target_organisation_id,r.target_person_id,r.role_id,r.effective_from::text AS effective_from,r.effective_to::text AS effective_to,r.unlinked_at,r.version,(r.unlinked_at IS NULL AND (r.effective_from IS NULL OR r.effective_from<=base_company_today(r.tenant_id,r.source_organisation_id)) AND (r.effective_to IS NULL OR r.effective_to>=base_company_today(r.tenant_id,r.source_organisation_id))) AS current";

/// One stored link. `current` is the judgment on the source company's day: linked and inside its
/// inclusive dates. The same row is read from either party's page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Relationship {
    pub id: RelationshipId,
    pub source_organisation_id: OrganisationId,
    pub target: PartyId,
    pub role_id: RelationshipRoleId,
    pub dates: EffectiveDates,
    pub unlinked_at: Option<SystemTime>,
    pub current: bool,
    pub version: i64,
}
impl Relationship {
    fn from_row(row: &Row) -> Result<Self> {
        fn internal<E>(_: E) -> Error {
            Error::Internal
        }
        let target = match (
            row.get::<_, Option<i64>>("target_organisation_id"),
            row.get::<_, Option<i64>>("target_person_id"),
        ) {
            (Some(id), None) => PartyId::Organisation(OrganisationId::new(id).map_err(internal)?),
            (None, Some(id)) => PartyId::Person(PersonId::new(id).map_err(internal)?),
            _ => return Err(Error::Internal),
        };
        let date = |field: &str| {
            row.get::<_, Option<String>>(field)
                .map(CalendarDate::try_from)
                .transpose()
                .map_err(internal)
        };
        Ok(Self {
            id: RelationshipId::new(row.get("id")).map_err(internal)?,
            source_organisation_id: OrganisationId::new(row.get("source_organisation_id"))
                .map_err(internal)?,
            target,
            role_id: RelationshipRoleId::new(row.get("role_id")).map_err(internal)?,
            dates: EffectiveDates::new(date("effective_from")?, date("effective_to")?)
                .map_err(internal)?,
            unlinked_at: row.get("unlinked_at"),
            current: row.get("current"),
            version: row.get("version"),
        })
    }
    pub fn unlinked(&self) -> bool {
        self.unlinked_at.is_some()
    }
    /// The K0 contract shape of this link.
    pub fn to_contract(&self) -> bilibi_party::Relationship {
        bilibi_party::Relationship {
            id: self.id,
            version: self.version,
            relationship: RelationshipInput {
                source_organisation_id: self.source_organisation_id,
                target: self.target,
                role_id: self.role_id,
                dates: self.dates.clone(),
            },
        }
    }
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("relationship serializes")
    }
}

/// One current directed relationship under `admin.company.view`, on the
/// caller's connection. Dates include both endpoints and NULL is unbounded.
/// Retiring a role prevents new assignments but keeps existing links effective.
/// Overlapping intervals resolve by latest start, then id; an absent, deleted
/// or other-tenant company never supplies a relationship.
pub async fn current(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    source: OrganisationId,
    target: PartyId,
    role: RelationshipRoleId,
) -> Result<Option<Relationship>> {
    crate::setup::refuse(scope)?;
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    let (organisation, person) = split(target);
    client.query_opt(
        &format!("SELECT {COLUMNS} FROM company_relationships r JOIN companies s ON s.tenant_id=r.tenant_id AND s.id=r.source_organisation_id LEFT JOIN companies o ON o.tenant_id=r.tenant_id AND o.id=r.target_organisation_id WHERE r.tenant_id=$1 AND r.source_organisation_id=$2 AND r.target_organisation_id IS NOT DISTINCT FROM $3 AND r.target_person_id IS NOT DISTINCT FROM $4 AND r.role_id=$5 AND r.unlinked_at IS NULL AND (r.effective_from IS NULL OR r.effective_from<=(SELECT base_company_today($1,$2))) AND (r.effective_to IS NULL OR r.effective_to>=(SELECT base_company_today($1,$2))) AND s.deleted_at IS NULL AND (r.target_organisation_id IS NULL OR o.deleted_at IS NULL) ORDER BY r.effective_from DESC NULLS LAST,r.id DESC LIMIT 1"),
        &[&scope.tenant(), &source.get(), &organisation, &person, &role.get()],
    ).await?.as_ref().map(Relationship::from_row).transpose()
}

/// [`current`] for a list of targets, with one permission check and one read:
/// at most one relationship for each target, and none for a target without one.
pub async fn current_among(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    source: OrganisationId,
    targets: &[PartyId],
    role: RelationshipRoleId,
) -> Result<Vec<Relationship>> {
    crate::setup::refuse(scope)?;
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    let organisations: Vec<i64> = targets.iter().filter_map(|t| split(*t).0).collect();
    let people: Vec<i64> = targets.iter().filter_map(|t| split(*t).1).collect();
    client.query(
        &format!("SELECT DISTINCT ON (r.target_organisation_id,r.target_person_id) {COLUMNS} FROM company_relationships r JOIN companies s ON s.tenant_id=r.tenant_id AND s.id=r.source_organisation_id LEFT JOIN companies o ON o.tenant_id=r.tenant_id AND o.id=r.target_organisation_id WHERE r.tenant_id=$1 AND r.source_organisation_id=$2 AND (r.target_organisation_id=ANY($3) OR r.target_person_id=ANY($4)) AND r.role_id=$5 AND r.unlinked_at IS NULL AND (r.effective_from IS NULL OR r.effective_from<=(SELECT base_company_today($1,$2))) AND (r.effective_to IS NULL OR r.effective_to>=(SELECT base_company_today($1,$2))) AND s.deleted_at IS NULL AND (r.target_organisation_id IS NULL OR o.deleted_at IS NULL) ORDER BY r.target_organisation_id,r.target_person_id,r.effective_from DESC NULLS LAST,r.id DESC"),
        &[&scope.tenant(), &source.get(), &organisations, &people, &role.get()],
    ).await?.iter().map(Relationship::from_row).collect()
}

/// Which way a link runs relative to the party whose page lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// The listed party is the source: the role's `name` describes the other.
    Outgoing,
    /// The listed party is the target: the role's `inverse_name` describes the other.
    Incoming,
}
/// A link as a party's page shows it: the other party, its label from this
/// party's perspective and the role's catalog facts.
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub relationship: Relationship,
    pub direction: Direction,
    pub other: PartyId,
    pub other_name: String,
    /// The other company's code; a person has none.
    pub other_code: Option<String>,
    pub role: RelationshipRole,
    /// What the other party is to this one.
    pub label: String,
}
impl Entry {
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = self.relationship.to_json();
        value["direction"] = json!(self.direction);
        value["other"] = json!(self.other);
        value["other_name"] = json!(self.other_name);
        value["other_code"] = json!(self.other_code);
        value["role_code"] = json!(self.role.code);
        value["role_name"] = json!(self.role.name);
        value["role_inverse_name"] = json!(self.role.inverse_name);
        value["role_retired_on"] = json!(self.role.retired_on);
        value["label"] = json!(self.label);
        value
    }
}

const ROLE_COLUMNS: &str = "t.code AS role_code,t.name AS role_name,t.inverse_name AS role_inverse_name,t.retired_on::text AS role_retired_on,t.version AS role_version";
fn role_from_row(row: &Row) -> Result<RelationshipRole> {
    Ok(RelationshipRole {
        id: RelationshipRoleId::new(row.get("role_id")).map_err(|_| Error::Internal)?,
        code: row.get("role_code"),
        name: row.get("role_name"),
        inverse_name: row.get("role_inverse_name"),
        retired_on: row
            .get::<_, Option<String>>("role_retired_on")
            .map(CalendarDate::try_from)
            .transpose()
            .map_err(|_| Error::Internal)?,
        version: row.get("role_version"),
    })
}
fn select(filter: &str) -> String {
    format!("SELECT {COLUMNS},{ROLE_COLUMNS},s.name AS source_name,s.legal_name AS source_legal_name,s.code AS source_code,o.name AS target_name,o.legal_name AS target_legal_name,o.code AS target_code,count(*) OVER () AS total FROM company_relationships r JOIN company_relationship_roles t ON t.tenant_id=r.tenant_id AND t.id=r.role_id JOIN companies s ON s.tenant_id=r.tenant_id AND s.id=r.source_organisation_id LEFT JOIN companies o ON o.tenant_id=r.tenant_id AND o.id=r.target_organisation_id WHERE r.tenant_id=$1 AND {filter}")
}
/// The most links one page holds. Every person on a page is named in one
/// Principal Directory call, so a page stays far below its ceiling.
pub const MAX_PAGE_SIZE: i64 = 300;
/// The most linked people a search can name: the Principal Directory's
/// ceiling. A company linked to more is refused a search, never given a
/// partial one.
const MAX_SEARCHED_PEOPLE: usize = bilibi_principal_directory::MAX_CEILING;
/// One page of `filter` (its page size `$4`, its offset `$5`) in the order a
/// party's page reads: the other company's name, then the label, then id.
/// `outgoing` is true on the rows whose source is the listed party. A person
/// target has no name here (Person names it), so links to people follow the
/// companies, by label and then in the order they were made; under a search
/// they follow in the name order the Principal Directory gave.
///
/// A search (`$7`, an escaped ILIKE pattern) keeps the links whose other
/// company's name, legal name or code contains it, and the links to the
/// people of `$6`, the linked people whose names matched.
fn page_of(filter: &str, outgoing: &str) -> String {
    let matches = |c: &str| {
        format!("({c}.name ILIKE $7 OR COALESCE({c}.legal_name,'') ILIKE $7 OR COALESCE({c}.code,'') ILIKE $7)")
    };
    format!(
        "{} AND ($7::text IS NULL OR CASE WHEN {outgoing} THEN (r.target_person_id=ANY($6::bigint[]) OR {}) ELSE {} END) ORDER BY lower(CASE WHEN {outgoing} THEN COALESCE(NULLIF(btrim(o.name),''),NULLIF(btrim(o.legal_name),'')) ELSE COALESCE(NULLIF(btrim(s.name),''),NULLIF(btrim(s.legal_name),'')) END) NULLS LAST,array_position($6::bigint[],r.target_person_id),lower(CASE WHEN {outgoing} THEN t.name ELSE t.inverse_name END),r.id LIMIT $4 OFFSET $5",
        select(filter),
        matches("o"),
        matches("s")
    )
}
/// What narrows a party's links besides its page: `history` adds ended and
/// unlinked links; under a search, `pattern` is the escaped text and
/// `persons` the linked people whose names matched it.
struct Narrow {
    history: bool,
    persons: Option<Vec<i64>>,
    pattern: Option<String>,
}
impl Narrow {
    /// `persons` reads the people `party` links to (`$1` tenant, `$2` party,
    /// `$3` history, `$4` limit), only when there is a search; `None` when
    /// the party links to no one.
    async fn new(
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        directory: &PrincipalDirectory,
        party: i64,
        history: bool,
        search: &str,
        persons: Option<&str>,
    ) -> Result<Self> {
        let search = search.trim();
        if search.is_empty() {
            return Ok(Self {
                history,
                persons: None,
                pattern: None,
            });
        }
        if search.chars().count() > MAX_SEARCH {
            return Err(Error::refused(format!(
                "Search for at most {MAX_SEARCH} characters."
            )));
        }
        let limit = MAX_SEARCHED_PEOPLE as i64 + 1;
        let candidates = match persons {
            Some(sql) => client
                .query(sql, &[&scope.tenant(), &party, &history, &limit])
                .await?
                .iter()
                .map(|row| PrincipalRef::new(PrincipalKind::Person, row.get(0)))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| Error::Internal)?,
            None => Vec::new(),
        };
        if candidates.len() > MAX_SEARCHED_PEOPLE {
            return Err(Error::refused(format!(
                "This company is linked to more than {MAX_SEARCHED_PEOPLE} people, too many to search by name. Page through the list instead."
            )));
        }
        let persons = if candidates.is_empty() {
            Vec::new()
        } else {
            directory
                .rank(
                    client,
                    scope,
                    &candidates,
                    &Query::default().search(search).ceiling(MAX_SEARCHED_PEOPLE),
                )
                .await
                .map_err(|_| Error::Internal)?
                .named
                .iter()
                .map(|named| named.principal.id())
                .collect()
        };
        Ok(Self {
            history,
            persons: Some(persons),
            pattern: Some(format!("%{}%", organisation::escape_like(search))),
        })
    }
}
/// The longest search text, the Principal Directory's own limit.
const MAX_SEARCH: usize = 200;
/// One page of a party's links and how many links the party has in all.
#[derive(Clone, Debug)]
pub struct Links {
    pub entries: Vec<Entry>,
    pub total: i64,
}
/// Which page of a party's links to read; `page` counts from 1 and the size
/// is held to `1..=MAX_PAGE_SIZE`.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    pub page: i64,
    pub page_size: i64,
}
impl Window {
    fn bounds(self) -> (i64, i64) {
        let size = self.page_size.clamp(1, MAX_PAGE_SIZE);
        (size, (self.page.max(1) - 1).saturating_mul(size))
    }
}
async fn links(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    directory: &PrincipalDirectory,
    party: PartyId,
    sql: &str,
    narrow: Narrow,
    window: Window,
) -> Result<Links> {
    let id = match party {
        PartyId::Organisation(id) => id.get(),
        PartyId::Person(id) => id.get(),
    };
    let (limit, offset) = window.bounds();
    let Narrow {
        history,
        persons,
        pattern,
    } = narrow;
    let rows = client
        .query(
            sql,
            &[
                &scope.tenant(),
                &id,
                &history,
                &limit,
                &offset,
                &persons,
                &pattern,
            ],
        )
        .await?;
    let total = match rows.first() {
        Some(row) => row.get("total"),
        // A page past the end still says how many links there are.
        None if offset > 0 => client
            .query(
                sql,
                &[
                    &scope.tenant(),
                    &id,
                    &history,
                    &1_i64,
                    &0_i64,
                    &persons,
                    &pattern,
                ],
            )
            .await?
            .first()
            .map_or(0, |row| row.get("total")),
        None => 0,
    };
    Ok(Links {
        entries: entries(client, scope, directory, party, &rows).await?,
        total,
    })
}
/// Rows as entries from `party`'s perspective, in the rows' order, person
/// targets named through the Principal Directory (a retired or unnamed
/// person keeps a durable label).
async fn entries(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    directory: &PrincipalDirectory,
    party: PartyId,
    rows: &[Row],
) -> Result<Vec<Entry>> {
    let mut persons = Vec::new();
    for row in rows {
        if let Some(id) = row.get::<_, Option<i64>>("target_person_id") {
            persons
                .push(PrincipalRef::new(PrincipalKind::Person, id).map_err(|_| Error::Internal)?);
        }
    }
    let names: HashMap<i64, String> = if persons.is_empty() {
        HashMap::new()
    } else {
        let ranked = directory
            .rank(client, scope, &persons, &Query::default())
            .await
            .map_err(|_| Error::Internal)?;
        persons
            .iter()
            .map(|principal| (principal.id(), ranked.label(*principal)))
            .collect()
    };
    let mut entries = Vec::new();
    for row in rows {
        let relationship = Relationship::from_row(row)?;
        let role = role_from_row(row)?;
        let outgoing = PartyId::Organisation(relationship.source_organisation_id) == party;
        let (direction, other, other_name, other_code, label) = if outgoing {
            let (other_name, other_code) = match relationship.target {
                PartyId::Organisation(_) => (
                    organisation::trading_name(
                        &row.get::<_, String>("target_name"),
                        row.get::<_, Option<String>>("target_legal_name").as_deref(),
                    ),
                    row.get::<_, Option<String>>("target_code"),
                ),
                PartyId::Person(id) => (names.get(&id.get()).cloned().unwrap_or_default(), None),
            };
            (
                Direction::Outgoing,
                relationship.target,
                other_name,
                other_code,
                role.name.clone(),
            )
        } else {
            let other_name = organisation::trading_name(
                &row.get::<_, String>("source_name"),
                row.get::<_, Option<String>>("source_legal_name").as_deref(),
            );
            (
                Direction::Incoming,
                PartyId::Organisation(relationship.source_organisation_id),
                other_name,
                Some(row.get::<_, String>("source_code")),
                role.inverse_name.clone(),
            )
        };
        entries.push(Entry {
            relationship,
            direction,
            other,
            other_name,
            other_code,
            role,
            label,
        });
    }
    Ok(entries)
}

/// Current links only, unless `$3` asks for history too.
const CURRENT: &str =
    "($3 OR (r.unlinked_at IS NULL AND (r.effective_to IS NULL OR r.effective_to>=base_company_today(r.tenant_id,r.source_organisation_id))))";
/// One page of the links on a company's page: outgoing where it is the
/// source and incoming where it is the target, under `admin.company.view`.
/// `history` adds ended and unlinked links. A non-blank `search` keeps the
/// links whose other party's name contains it: a company's name, legal name
/// or code, or a person's name as the Principal Directory gives it. A
/// company linked to more people than the directory can search is refused
/// (`Error::Refused`). A missing or cross-tenant company is `NotFound`.
pub async fn list_for_company(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    directory: &PrincipalDirectory,
    company: OrganisationId,
    history: bool,
    search: &str,
    window: Window,
) -> Result<Links> {
    crate::setup::refuse(scope)?;
    authorize_key(client, scope, VIEW).await?;
    organisation::require_live(client, scope, company.get()).await?;
    let narrow = Narrow::new(
        client,
        scope,
        directory,
        company.get(),
        history,
        search,
        Some(&format!("SELECT DISTINCT r.target_person_id FROM company_relationships r WHERE r.tenant_id=$1 AND r.source_organisation_id=$2 AND r.target_person_id IS NOT NULL AND {CURRENT} LIMIT $4")),
    )
    .await?;
    links(
        client,
        scope,
        directory,
        PartyId::Organisation(company),
        &page_of(
            &format!("(r.source_organisation_id=$2 OR r.target_organisation_id=$2) AND {CURRENT}"),
            "r.source_organisation_id=$2",
        ),
        narrow,
        window,
    )
    .await
}
/// One page of the links on a person's page: every company that relates to
/// the person, under `admin.company.view`. A non-blank `search` keeps the
/// companies whose name, legal name or code contains it. The person's own
/// identity is not read here; a caller shows the page under Person's own
/// capability.
pub async fn list_for_person(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    directory: &PrincipalDirectory,
    person: PersonId,
    history: bool,
    search: &str,
    window: Window,
) -> Result<Links> {
    crate::setup::refuse(scope)?;
    authorize_key(client, scope, VIEW).await?;
    // Only companies link to a person, so no person is searched for.
    let narrow = Narrow::new(
        client,
        scope,
        directory,
        person.get(),
        history,
        search,
        None,
    )
    .await?;
    links(
        client,
        scope,
        directory,
        PartyId::Person(person),
        &page_of(&format!("r.target_person_id=$2 AND {CURRENT}"), "false"),
        narrow,
        window,
    )
    .await
}
/// One link on a company's page by id, from that company's perspective,
/// under `admin.company.view`: what an edit, end or unlink of the page acts
/// on. A link the company is no party to is `NotFound`.
pub async fn read_for_company(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    directory: &PrincipalDirectory,
    company: OrganisationId,
    id: RelationshipId,
) -> Result<Entry> {
    crate::setup::refuse(scope)?;
    authorize_key(client, scope, VIEW).await?;
    organisation::require_live(client, scope, company.get()).await?;
    let rows = client
        .query(
            &select("r.id=$2 AND (r.source_organisation_id=$3 OR r.target_organisation_id=$3)"),
            &[&scope.tenant(), &id.get(), &company.get()],
        )
        .await?;
    entries(
        client,
        scope,
        directory,
        PartyId::Organisation(company),
        &rows,
    )
    .await?
    .pop()
    .ok_or(Error::NotFound)
}
/// One link under `admin.company.view`, from its source's perspective.
pub async fn read(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    directory: &PrincipalDirectory,
    id: RelationshipId,
) -> Result<Entry> {
    crate::setup::refuse(scope)?;
    authorize_key(client, scope, VIEW).await?;
    let rows = client
        .query(&select("r.id=$2"), &[&scope.tenant(), &id.get()])
        .await?;
    let source = rows
        .first()
        .map(|row| row.get::<_, i64>("source_organisation_id"))
        .ok_or(Error::NotFound)?;
    let source = OrganisationId::new(source).map_err(|_| Error::Internal)?;
    entries(
        client,
        scope,
        directory,
        PartyId::Organisation(source),
        &rows,
    )
    .await?
    .pop()
    .ok_or(Error::NotFound)
}

async fn raw(
    client: &impl GenericClient,
    tenant: i64,
    id: RelationshipId,
    lock: bool,
) -> Result<Option<Relationship>> {
    client
        .query_opt(
            &format!(
                "SELECT {COLUMNS} FROM company_relationships r WHERE r.tenant_id=$1 AND r.id=$2{}",
                if lock { " FOR UPDATE" } else { "" }
            ),
            &[&tenant, &id.get()],
        )
        .await?
        .as_ref()
        .map(Relationship::from_row)
        .transpose()
}

/// Locks the companies a link names, ascending, each required writable. The
/// source is the caller's own record (`Archived`/`NotFound`); an archived or
/// missing organisation target is a refusal of the `target` field. `retiring`
/// (end, unlink) accepts one archived side, so a live company can still end
/// or unlink its link to an archived one; with both sides archived, or a
/// person target and an archived source, it is `Archived`.
async fn lock_parties(
    client: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    source: OrganisationId,
    target: Option<OrganisationId>,
    retiring: bool,
) -> std::result::Result<Option<FieldError>, WriteError> {
    let mut companies = vec![source];
    companies.extend(target);
    companies.sort_unstable();
    companies.dedup();
    let mut live = false;
    for company in companies {
        match lock_account_company(client, scope, company).await {
            Ok(_) => live = true,
            // `require_writable` took the row lock before it read the status.
            Err(WriteError::Archived) if retiring => {}
            Err(error) if company == source => return Err(error),
            Err(WriteError::Archived) => return Ok(Some(FieldError::new("target", "is archived"))),
            Err(WriteError::NotFound) => {
                return Ok(Some(FieldError::new("target", "does not exist")))
            }
            Err(error) => return Err(error),
        }
    }
    if retiring && !live {
        return Err(WriteError::Archived);
    }
    Ok(None)
}
/// A person target is proven live, scoped and unretired through Tenancy's
/// bound Person provider; an unbound provider (Person not installed)
/// refuses, and a number alone is never a proof.
async fn prove_person(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    proofs: &PartyProofs,
    person: PersonId,
) -> Result<Option<FieldError>> {
    match proofs.person(client, scope, person).await {
        Ok(_) => Ok(None),
        Err(Error::NotFound) => Ok(Some(FieldError::new(
            "target",
            "does not exist or is retired",
        ))),
        Err(Error::Forbidden) => Ok(Some(FieldError::new(
            "target",
            "persons are not available in this installation",
        ))),
        Err(error) => Err(error),
    }
}
/// The partner right a relationship role requires on top of company update
/// reach, or `None` for roles outside customer, prospect and vendor standing.
pub(crate) fn role_partner_right(code: &str) -> Option<&'static str> {
    match code {
        "customer" | "prospect" => Some(CUSTOMERS),
        "vendor" => Some(VENDORS),
        _ => None,
    }
}

/// Whether `scope` may assign, change, end or unlink a link with this
/// relationship role code, without logging a decision (for page controls).
pub(crate) async fn may_manage_role(
    client: &dyn ProofClient,
    scope: &Scope,
    role_code: &str,
) -> Result<bool> {
    let Some(right) = role_partner_right(role_code) else {
        return Ok(true);
    };
    Ok(scope.principal().is_some()
        || holds_proof(client, scope, TENANT_WIDE).await?
        || holds_proof(client, scope, right).await?)
}

/// Enforces the matching partner right (or tenant-wide reach) for `customer`,
/// `prospect` and `vendor` relationship writes (ADR 19). System principals and
/// all other relationship roles keep their existing rule.
pub(crate) async fn authorize_role(
    client: &dyn ProofClient,
    scope: &Scope,
    role_code: &str,
) -> Result<()> {
    let Some(right) = role_partner_right(role_code) else {
        return Ok(());
    };
    if scope.principal().is_some() {
        return Ok(());
    }
    if holds_proof(client, scope, TENANT_WIDE).await?
        && decide_proof(client, scope, TENANT_WIDE).await?.allowed
    {
        return Ok(());
    }
    if decide_proof(client, scope, right).await?.allowed {
        return Ok(());
    }
    Err(Error::Refused(bilibi_ui::forbidden_without_permission(
        &format!("manage {role_code} relationships"),
        organisation::permission_label(right),
    )))
}

/// What `assign` and its preview agree on before the row exists.
#[derive(Clone, Debug)]
pub struct Assignable {
    pub input: RelationshipInput,
    pub role: RelationshipRole,
}
async fn check_assign(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    proofs: &PartyProofs,
    input: &RelationshipInput,
    lock: bool,
) -> std::result::Result<Outcome<Assignable>, WriteError> {
    let source = input.source_organisation_id;
    authorize_record_target(client, scope, source.get(), UPDATE).await?;
    let mut errors = Vec::new();
    let role =
        match relationship_roles::assignable(client, scope.tenant(), input.role_id, lock).await? {
            Ok(role) => {
                authorize_role(client, scope, &role.code).await?;
                Some(role)
            }
            Err(error) => {
                errors.push(error);
                None
            }
        };
    match input.target {
        PartyId::Organisation(target) if target == source => {
            errors.push(FieldError::new("target", "cannot be the source company"));
        }
        PartyId::Organisation(target) => {
            if organisation::identity(client, scope, target.get())
                .await?
                .is_none()
            {
                errors.push(FieldError::new("target", "does not exist"));
            } else if !lock
                && organisation::require_writable(client, scope, target.get(), false)
                    .await
                    .is_err()
            {
                errors.push(FieldError::new("target", "is archived"));
            }
        }
        PartyId::Person(person) => {
            errors.extend(prove_person(client, scope, proofs, person).await?)
        }
    }
    if !errors.is_empty() {
        return Ok(Outcome::Refused(errors));
    }
    let (target_organisation, target_person) = split(input.target);
    let duplicate = client
        .query_opt(
            "SELECT id FROM company_relationships WHERE tenant_id=$1 AND source_organisation_id=$2 AND target_organisation_id IS NOT DISTINCT FROM $3 AND target_person_id IS NOT DISTINCT FROM $4 AND role_id=$5 AND effective_from IS NOT DISTINCT FROM $6::text::date AND unlinked_at IS NULL",
            &[&scope.tenant(), &source.get(), &target_organisation, &target_person, &input.role_id.get(), &input.dates.from().map(CalendarDate::as_str)],
        )
        .await
        .map_err(Error::from)?
        .is_some();
    if duplicate {
        return Ok(Outcome::Refused(vec![FieldError::new(
            "role_id",
            "is already assigned to this target from the same start",
        )]));
    }
    Ok(Outcome::Saved(Assignable {
        input: input.clone(),
        role: role.ok_or(Error::Internal)?,
    }))
}
fn split(target: PartyId) -> (Option<i64>, Option<i64>) {
    match target {
        PartyId::Organisation(id) => (Some(id.get()), None),
        PartyId::Person(id) => (None, Some(id.get())),
    }
}
/// Validates an assignment without locking or writing (the agent preview):
/// reach over the source, a live target, an unretired role, no duplicate.
pub async fn preview_assign(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    proofs: &PartyProofs,
    input: &RelationshipInput,
) -> std::result::Result<Outcome<Assignable>, WriteError> {
    crate::setup::refuse(scope)?;
    check_assign(client, scope, proofs, input, false).await
}
/// Assigns a role from a company to an organisation or person as an audited
/// mutation: `admin.company.update` with reach over the source now, both
/// companies locked writable, the person proven, the role locked unretired
/// and no exact duplicate. Shares the caller's transaction; never commits.
pub async fn assign(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    proofs: &PartyProofs,
    input: &RelationshipInput,
) -> std::result::Result<Outcome<Relationship>, WriteError> {
    crate::setup::refuse(scope)?;
    authorize_record_target(tx.sql(), scope, input.source_organisation_id.get(), UPDATE).await?;
    let target_organisation = match input.target {
        PartyId::Organisation(target) if target != input.source_organisation_id => Some(target),
        _ => None,
    };
    if let Some(error) = lock_parties(
        tx.sql(),
        scope,
        input.source_organisation_id,
        target_organisation,
        false,
    )
    .await?
    {
        return Ok(Outcome::Refused(vec![error]));
    }
    let assignable = match check_assign(tx.sql(), scope, proofs, input, true).await? {
        Outcome::Saved(assignable) => assignable,
        Outcome::Refused(errors) => return Ok(Outcome::Refused(errors)),
    };
    let tenant = scope.tenant();
    let (target_organisation, target_person) = split(assignable.input.target);
    let from = assignable.input.dates.from().map(|d| d.as_str().to_owned());
    let to = assignable.input.dates.to().map(|d| d.as_str().to_owned());
    let source = assignable.input.source_organisation_id.get();
    let role = assignable.role.id.get();
    let created = tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("INSERT INTO company_relationships AS r(tenant_id,source_organisation_id,target_organisation_id,target_person_id,role_id,effective_from,effective_to) VALUES($1,$2,$3,$4,$5,$6::text::date,$7::text::date) RETURNING {COLUMNS}"), &[&tenant,&source,&target_organisation,&target_person,&role,&from,&to]).await?;
                let created = Relationship::from_row(&row)?;
                let change = Change { kind: "company.relationship".into(), id: created.id.get(), old: serde_json::Value::Null, new: created.to_json() };
                Ok((created, vec![change]))
            })
        })
        .await?;
    Ok(Outcome::Saved(created))
}

/// What a dates edit submits: only the period
/// changes; the parties and role of a link are its identity).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RelationshipUpdate {
    pub dates: EffectiveDates,
    pub version: i64,
}
/// The link a write will change, locked with its companies: reach over the
/// source or the organisation target, both companies writable (one archived
/// side is enough to end or unlink, `retiring`), `Stale` on a version
/// mismatch, `NotFound` once unlinked.
async fn lock_for_write(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    id: RelationshipId,
    version: i64,
    retiring: bool,
) -> std::result::Result<Relationship, WriteError> {
    let before = raw(tx.sql(), scope.tenant(), id, false)
        .await?
        .ok_or(WriteError::NotFound)?;
    authorize_link_write(tx.sql(), scope, &before).await?;
    let target_organisation = match before.target {
        PartyId::Organisation(target) => Some(target),
        PartyId::Person(_) => None,
    };
    if let Some(error) = lock_parties(
        tx.sql(),
        scope,
        before.source_organisation_id,
        target_organisation,
        retiring,
    )
    .await?
    {
        return Err(WriteError::Invalid(vec![error]));
    }
    let before = raw(tx.sql(), scope.tenant(), id, true)
        .await?
        .ok_or(WriteError::NotFound)?;
    if before.unlinked() {
        return Err(WriteError::NotFound);
    }
    if before.version != version {
        return Err(WriteError::Stale);
    }
    Ok(before)
}
/// Either company of a link may administer it; a person target confers nothing.
/// Customer, prospect and vendor links also require the matching partner right
/// or tenant-wide reach.
async fn authorize_link_write(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    link: &Relationship,
) -> Result<()> {
    match authorize_record_target(client, scope, link.source_organisation_id.get(), UPDATE).await {
        Ok(_) => {}
        Err(Error::Forbidden) => match link.target {
            PartyId::Organisation(target) => {
                authorize_record_target(client, scope, target.get(), UPDATE).await?;
            }
            PartyId::Person(_) => return Err(Error::Forbidden),
        },
        Err(error) => return Err(error),
    }
    let role_code = relationship_roles::code_by_id(client, scope.tenant(), link.role_id)
        .await?
        .ok_or(Error::Internal)?;
    authorize_role(client, scope, &role_code).await
}
/// The link as an update, end or unlink will find it (the agent previews):
/// authorized, linked and at the expected version, without locks.
pub async fn preview_write(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: RelationshipId,
    version: i64,
) -> std::result::Result<Relationship, WriteError> {
    crate::setup::refuse(scope)?;
    let before = raw(client, scope.tenant(), id, false)
        .await?
        .ok_or(WriteError::NotFound)?;
    authorize_link_write(client, scope, &before).await?;
    if before.unlinked() {
        return Err(WriteError::NotFound);
    }
    if before.version != version {
        return Err(WriteError::Stale);
    }
    Ok(before)
}
async fn write_dates(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    before: Relationship,
    dates: &EffectiveDates,
) -> std::result::Result<Relationship, WriteError> {
    let (target_organisation, target_person) = split(before.target);
    let duplicate = tx.sql()
        .query_opt(
            "SELECT id FROM company_relationships WHERE tenant_id=$1 AND source_organisation_id=$2 AND target_organisation_id IS NOT DISTINCT FROM $3 AND target_person_id IS NOT DISTINCT FROM $4 AND role_id=$5 AND effective_from IS NOT DISTINCT FROM $6::text::date AND unlinked_at IS NULL AND id<>$7",
            &[&scope.tenant(), &before.source_organisation_id.get(), &target_organisation, &target_person, &before.role_id.get(), &dates.from().map(CalendarDate::as_str), &before.id.get()],
        )
        .await
        .map_err(Error::from)?
        .is_some();
    if duplicate {
        return Err(WriteError::Invalid(vec![FieldError::new(
            "effective_from",
            "is already the start of another interval of this role",
        )]));
    }
    let tenant = scope.tenant();
    let id = before.id.get();
    let from = dates.from().map(|d| d.as_str().to_owned());
    let to = dates.to().map(|d| d.as_str().to_owned());
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("UPDATE company_relationships AS r SET effective_from=$3::text::date,effective_to=$4::text::date,version=version+1,updated_at=now() WHERE r.tenant_id=$1 AND r.id=$2 RETURNING {COLUMNS}"), &[&tenant,&id,&from,&to]).await?;
                let saved = Relationship::from_row(&row)?;
                let change = Change { kind: "company.relationship".into(), id, old: before.to_json(), new: saved.to_json() };
                Ok((saved, vec![change]))
            })
        })
        .await?)
}
/// Replaces a link's effective dates under `admin.company.update`.
pub async fn update(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: RelationshipId,
    update: &RelationshipUpdate,
) -> std::result::Result<Relationship, WriteError> {
    crate::setup::refuse(scope)?;
    let before = lock_for_write(tx, scope, id, update.version, false).await?;
    write_dates(tx, scope, before, &update.dates).await
}
/// Ends a link on `effective_to` (inclusive), keeping its start; the day
/// must not precede the start. An already ended link may be ended earlier
/// or later; unlinking is the way to retract a link entirely.
pub async fn end(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: RelationshipId,
    version: i64,
    effective_to: &CalendarDate,
) -> std::result::Result<Relationship, WriteError> {
    crate::setup::refuse(scope)?;
    let before = lock_for_write(tx, scope, id, version, true).await?;
    let dates = EffectiveDates::new(before.dates.from().cloned(), Some(effective_to.clone()))
        .map_err(|_| {
            WriteError::Invalid(vec![FieldError::new(
                "effective_to",
                "must be on or after effective from date",
            )])
        })?;
    write_dates(tx, scope, before, &dates).await
}
/// Unlinks: the row remains, with its dates and role, as history. No
/// cascade reaches the parties or the role.
pub async fn unlink(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: RelationshipId,
    version: i64,
) -> std::result::Result<Relationship, WriteError> {
    crate::setup::refuse(scope)?;
    let before = lock_for_write(tx, scope, id, version, true).await?;
    let tenant = scope.tenant();
    let row_id = before.id.get();
    Ok(tx
        .mutate(move |sql| {
            Box::pin(async move {
                let row = sql.query_one(&format!("UPDATE company_relationships AS r SET unlinked_at=now(),version=version+1,updated_at=now() WHERE r.tenant_id=$1 AND r.id=$2 RETURNING {COLUMNS}"), &[&tenant,&row_id]).await?;
                let saved = Relationship::from_row(&row)?;
                let change = Change { kind: "company.relationship".into(), id: row_id, old: before.to_json(), new: saved.to_json() };
                Ok((saved, vec![change]))
            })
        })
        .await?)
}
