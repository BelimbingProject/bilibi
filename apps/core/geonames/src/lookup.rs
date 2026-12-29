//! The public lookup API. Every method is a global reference-data read: no
//! tenant, no scope. Capability checks belong to the screens and operations
//! that call these (`admin.geonames.list` for the indexes), never to an
//! address form's lookup.
use crate::model::*;
use crate::query::*;
use bilibi_database::{Db, MutationBoundary, Result};
use bilibi_tenancy::{ProofClient, ReadClient, UnitRead};
use std::sync::Arc;
use tokio_postgres::GenericClient;

const POSTCODE_SEARCH_LIMIT: i64 = 10;
const CITY_SEARCH_LIMIT: i64 = 15;
const POSTCODE_LOOKUP_LIMIT: i64 = 100;
const MAX_POSTCODE: usize = 20;
const MAX_ADMIN1_INPUT: usize = 255;
const MAX_GLOBAL_ADMIN1: i64 = 10_000;
const MAX_AMBIGUOUS_SUGGESTIONS: usize = 5;

/// Outcome of resolving a user- or agent-supplied first-level division
/// (canonical code, country-scoped suffix, or human-readable name) against
/// `geonames_admin1`.
#[derive(Clone, Debug, PartialEq)]
pub enum Admin1Resolution {
    /// Unambiguously resolved to one division (`division.code` is canonical).
    Resolved(Admin1Summary),
    /// The input named a canonical code belonging to a different country.
    WrongCountry(Admin1Summary),
    /// Multiple divisions matched; callers must refuse rather than guess.
    Ambiguous(Vec<Admin1Summary>),
    /// No division matched.
    NotFound,
}

/// Formats ambiguous division matches for a field error message, listing
/// canonical codes and names (capped at 5 suggestions).
pub fn format_ambiguous_admin1(matches: &[Admin1Summary]) -> String {
    let listed: Vec<String> = matches
        .iter()
        .take(MAX_AMBIGUOUS_SUGGESTIONS)
        .map(|d| format!("{} ({})", d.code, d.name))
        .collect();
    let rest = matches.len().saturating_sub(listed.len());
    if rest > 0 {
        format!(
            "matches multiple divisions: {}, and {rest} more",
            listed.join(", ")
        )
    } else {
        format!("matches multiple divisions: {}", listed.join(", "))
    }
}

pub struct Geonames {
    /// Operator corrections (`corrections`) are business writes and go
    /// through mutation capture; lookups and the import do not.
    pub(crate) boundary: Arc<MutationBoundary>,
}

/// Whether `iso` names an imported country, on the caller's connection or
/// transaction. Company validates a jurisdiction with it inside its own write.
pub async fn country_known(client: &impl GenericClient, iso: &str) -> Result<bool> {
    let Some(iso) = normalize_iso(iso) else {
        return Ok(false);
    };
    Ok(client
        .query_opt("SELECT 1 FROM geonames_countries WHERE iso=$1", &[&iso])
        .await?
        .is_some())
}
/// One imported country by ISO code, on the caller's connection or
/// transaction.
pub async fn country_summary(
    client: &(impl ProofClient + ?Sized),
    iso: &str,
) -> Result<Option<CountrySummary>> {
    let Some(iso) = normalize_iso(iso) else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT {} FROM geonames_countries WHERE iso=$1",
        CountrySummary::COLUMNS
    );
    let row = client.query_opt(&sql, &[&iso]).await?;
    Ok(row.as_ref().map(CountrySummary::from_row))
}
pub fn normalize_iso(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() == 2 && value.bytes().all(|byte| byte.is_ascii_alphabetic()))
        .then(|| value.to_ascii_uppercase())
}

impl Geonames {
    pub fn new(boundary: Arc<MutationBoundary>) -> Self {
        Self { boundary }
    }

    /// What this installation holds, including the migration's reference snapshot.
    pub async fn presence(&self, db: &Db) -> Result<Presence> {
        let row = db
            .get()
            .await?
            .query_one(
                "SELECT (SELECT count(*) FROM geonames_countries) AS countries,\
                 (SELECT count(*) FROM geonames_admin1) AS admin1,\
                 EXISTS (SELECT 1 FROM geonames_postcodes) AS postcodes,\
                 EXISTS (SELECT 1 FROM geonames_cities) AS cities",
                &[],
            )
            .await?;
        Ok(Presence {
            countries: row.get("countries"),
            admin1: row.get("admin1"),
            postcodes: row.get("postcodes"),
            cities: row.get("cities"),
        })
    }

    /// Every country, by name. At most `MAX_LIST`.
    pub async fn list_countries(&self, db: &Db) -> Result<Vec<CountrySummary>> {
        let sql = format!(
            "SELECT {} FROM geonames_countries ORDER BY country, iso LIMIT {MAX_LIST}",
            CountrySummary::COLUMNS
        );
        let rows = db.get().await?.query(&sql, &[]).await?;
        Ok(rows.iter().map(CountrySummary::from_row).collect())
    }

    /// Every country as a `("Name (ISO)", iso)` select option, ordered like
    /// `list_countries`.
    pub async fn country_options(&self, db: &Db) -> Result<Vec<(String, String)>> {
        let rows = db
            .get()
            .await?
            .query(
                &format!("SELECT country, iso FROM geonames_countries ORDER BY country, iso LIMIT {MAX_LIST}"),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| {
                let (name, iso): (String, String) = (row.get("country"), row.get("iso"));
                (format!("{name} ({iso})"), iso)
            })
            .collect())
    }

    pub async fn get_country(&self, db: &Db, iso: &str) -> Result<Option<CountrySummary>> {
        let Some(iso) = normalize_iso(iso) else {
            return Ok(None);
        };
        country_summary(&**db.get().await?, &iso).await
    }

    /// A bounded, searchable, sortable page of the Countries index.
    pub async fn page_countries(&self, db: &Db, query: &IndexQuery) -> Result<Page<CountryIndex>> {
        let n = Normal::<CountrySort>::of(query)?;
        let pattern = n.search.as_deref().map(bilibi_database::like_contains);
        let filter = "($1::text IS NULL OR c.country ILIKE $1 OR c.iso ILIKE $1)";
        let client = db.get().await?;
        let total: i64 = client
            .query_one(
                &format!("SELECT count(*) FROM geonames_countries c WHERE {filter}"),
                &[&pattern],
            )
            .await?
            .get(0);
        let sql = format!(
            "SELECT c.id,c.iso,c.country,c.capital,c.phone,c.currency_code,c.population,c.updated_at \
             FROM geonames_countries c WHERE {filter} ORDER BY {} {}, c.iso ASC LIMIT $2 OFFSET $3",
            n.sort.sql(),
            n.dir.sql()
        );
        let (limit, offset) = window(&n);
        let rows = client.query(&sql, &[&pattern, &limit, &offset]).await?;
        Ok(Page::new(
            rows.iter().map(CountryIndex::from_row).collect(),
            n.page,
            n.page_size,
            total as u64,
        ))
    }

    /// A page of the Admin1 index. `country_iso` filters to one country; a
    /// malformed value matches nothing rather than widening the query.
    pub async fn page_admin1(&self, db: &Db, query: &IndexQuery) -> Result<Page<Admin1Index>> {
        let n = Normal::<Admin1Sort>::of(query)?;
        let pattern = n.search.as_deref().map(bilibi_database::like_contains);
        let (filter_iso, impossible) = match query.country_iso.as_deref().map(str::trim) {
            None | Some("") => (None, false),
            Some(value) => match normalize_iso(value) {
                Some(iso) => (Some(iso), false),
                None => (None, true),
            },
        };
        if impossible {
            return Ok(Page::new(Vec::new(), n.page, n.page_size, 0));
        }
        let from = "FROM geonames_admin1 a LEFT JOIN geonames_countries c ON c.iso = a.country_iso \
                    WHERE ($1::text IS NULL OR a.name ILIKE $1 OR a.code ILIKE $1 OR c.country ILIKE $1) \
                    AND ($2::text IS NULL OR a.country_iso = $2)";
        let client = db.get().await?;
        let total: i64 = client
            .query_one(&format!("SELECT count(*) {from}"), &[&pattern, &filter_iso])
            .await?
            .get(0);
        let sql = format!(
            "SELECT a.id,a.country_iso,c.country AS country_name,a.code,a.name,a.alt_name,a.updated_at {from} \
             ORDER BY {} {}, a.name ASC, a.code ASC, a.id ASC LIMIT $3 OFFSET $4",
            n.sort.sql(),
            n.dir.sql()
        );
        let (limit, offset) = window(&n);
        let rows = client
            .query(&sql, &[&pattern, &filter_iso, &limit, &offset])
            .await?;
        Ok(Page::new(
            rows.iter().map(Admin1Index::from_row).collect(),
            n.page,
            n.page_size,
            total as u64,
        ))
    }

    /// Only the countries that have imported Admin1 divisions, by name.
    pub async fn admin1_filter_countries(&self, db: &Db) -> Result<Vec<CountryOption>> {
        let rows = db
            .get()
            .await?
            .query(
                &format!(
                    "SELECT c.iso, c.country FROM geonames_countries c \
                     WHERE EXISTS (SELECT 1 FROM geonames_admin1 a WHERE a.country_iso = c.iso) \
                     ORDER BY c.country, c.iso LIMIT {MAX_LIST}"
                ),
                &[],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| CountryOption {
                iso: row.get("iso"),
                country: row.get("country"),
            })
            .collect())
    }

    /// One division by its stored code; blank or unknown is `None`. Prefer
    /// this to listing a country when the code is already known.
    pub async fn get_admin1(&self, db: &Db, code: &str) -> Result<Option<Admin1Summary>> {
        let Some(code) = admin1_code(code) else {
            return Ok(None);
        };
        Self::admin1_by_code(&**db.get().await?, code).await
    }

    /// One division on the caller's held connection or transaction.
    pub async fn get_admin1_on(
        &self,
        client: &(impl ProofClient + ?Sized),
        code: &str,
    ) -> Result<Option<Admin1Summary>> {
        let Some(code) = admin1_code(code) else {
            return Ok(None);
        };
        Self::admin1_by_code(client, code).await
    }

    /// Resolves a canonical code (`MY.12`, case-insensitive), country-scoped
    /// code suffix (`12`, `CA`), or human-readable division name (`Selangor`,
    /// `Ile-de-France`, case- and diacritic-insensitive) to a canonical
    /// `Admin1Summary`. When `country_iso` is provided, lookup is scoped to
    /// that country; when omitted, only globally unambiguous codes or names
    /// resolve (never bare suffixes).
    pub async fn resolve_admin1(
        &self,
        db: &Db,
        country_iso: Option<&str>,
        input: &str,
    ) -> Result<Admin1Resolution> {
        resolve_admin1_using(&UnitRead(db), country_iso, input).await
    }

    /// `resolve_admin1` on the caller's held connection or transaction.
    pub async fn resolve_admin1_on(
        &self,
        client: &dyn ReadClient,
        country_iso: Option<&str>,
        input: &str,
    ) -> Result<Admin1Resolution> {
        resolve_admin1_using(client, country_iso, input).await
    }

    async fn admin1_by_code(
        client: &(impl ProofClient + ?Sized),
        code: &str,
    ) -> Result<Option<Admin1Summary>> {
        let sql = format!(
            "SELECT {} FROM geonames_admin1 WHERE code=$1",
            Admin1Summary::COLUMNS
        );
        let row = client.query_opt(&sql, &[&code]).await?;
        Ok(row.as_ref().map(Admin1Summary::from_row))
    }

    /// A country's divisions by name; an invalid country is empty.
    pub async fn list_admin1(&self, db: &Db, country_iso: &str) -> Result<Vec<Admin1Summary>> {
        self.list_admin1_using(&UnitRead(db), country_iso).await
    }

    async fn list_admin1_using(
        &self,
        client: &dyn ReadClient,
        country_iso: &str,
    ) -> Result<Vec<Admin1Summary>> {
        let Some(iso) = normalize_iso(country_iso) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT {} FROM geonames_admin1 WHERE country_iso=$1 ORDER BY name, code LIMIT {MAX_LIST}",
            Admin1Summary::COLUMNS
        );
        let rows = self.lookup_rows(client, &sql, &[&iso]).await?;
        Ok(rows.iter().map(Admin1Summary::from_row).collect())
    }

    /// Division options for one country, valued by the stored code. The label
    /// is the name, or `Name (code)` with `name_and_code` (the postcode form).
    pub async fn admin1_options(
        &self,
        db: &Db,
        country_iso: &str,
        name_and_code: bool,
    ) -> Result<Vec<(String, String)>> {
        let divisions = self.list_admin1(db, country_iso).await?;
        Ok(admin1_choices(divisions, name_and_code))
    }

    pub async fn admin1_options_on(
        &self,
        client: &dyn ReadClient,
        country_iso: &str,
        name_and_code: bool,
    ) -> Result<Vec<(String, String)>> {
        let divisions = self.list_admin1_using(client, country_iso).await?;
        Ok(admin1_choices(divisions, name_and_code))
    }

    /// A page of the Postcodes index (search over code, place, ISO and
    /// country), each row with its provenance and revision.
    pub async fn page_postcodes(&self, db: &Db, query: &IndexQuery) -> Result<Page<PostcodeIndex>> {
        let n = Normal::<PostcodeSort>::of(query)?;
        let pattern = n.search.as_deref().map(bilibi_database::like_contains);
        let from = format!(
            "{} WHERE ($1::text IS NULL OR p.postcode ILIKE $1 OR p.place_name ILIKE $1 \
             OR p.country_iso ILIKE $1 OR c.country ILIKE $1)",
            PostcodeIndex::FROM
        );
        let client = db.get().await?;
        let total: i64 = client
            .query_one(&format!("SELECT count(*) {from}"), &[&pattern])
            .await?
            .get(0);
        let sql = format!(
            "SELECT {} {from} ORDER BY {} {}, p.postcode ASC, p.place_name ASC, p.id ASC LIMIT $2 OFFSET $3",
            PostcodeIndex::COLUMNS,
            n.sort.sql(),
            n.dir.sql()
        );
        let (limit, offset) = window(&n);
        let rows = client.query(&sql, &[&pattern, &limit, &offset]).await?;
        Ok(Page::new(
            rows.iter().map(PostcodeIndex::from_row).collect(),
            n.page,
            n.page_size,
            total as u64,
        ))
    }

    /// Imported-postcode totals per country: unpaginated, unaffected by the
    /// index search, bounded by the imported-country set.
    pub async fn list_postcode_country_summaries(
        &self,
        db: &Db,
        query: &IndexQuery,
    ) -> Result<Vec<PostcodeCountrySummary>> {
        let sort = SummarySort::resolve(query.sort_by.as_deref());
        let dir = query
            .sort_dir
            .as_deref()
            .and_then(Dir::parse)
            .unwrap_or_else(|| sort.initial());
        let sql = format!(
            "SELECT p.country_iso, COALESCE(c.country, p.country_iso) AS country_name, count(*) AS record_count \
             FROM geonames_postcodes p LEFT JOIN geonames_countries c ON c.iso = p.country_iso \
             GROUP BY p.country_iso, c.country ORDER BY {} {}, p.country_iso ASC LIMIT {MAX_LIST}",
            sort.sql(),
            dir.sql()
        );
        let rows = db.get().await?.query(&sql, &[]).await?;
        Ok(rows
            .iter()
            .map(|row| PostcodeCountrySummary {
                country_iso: row.get("country_iso"),
                country_name: row.get("country_name"),
                record_count: row.get("record_count"),
            })
            .collect())
    }

    /// Distinct postcodes for an address form: a literal case-insensitive
    /// prefix within one country, ascending, at most ten. An empty prefix is
    /// the country's first ten; an invalid country is empty.
    pub async fn search_postcodes(
        &self,
        db: &Db,
        country_iso: &str,
        prefix: &str,
    ) -> Result<Vec<String>> {
        self.search_postcodes_on(&UnitRead(db), country_iso, prefix)
            .await
    }

    pub async fn search_postcodes_on(
        &self,
        client: &dyn ReadClient,
        country_iso: &str,
        prefix: &str,
    ) -> Result<Vec<String>> {
        let prefix = prefix.trim();
        let Some(iso) = normalize_iso(country_iso) else {
            return Ok(Vec::new());
        };
        if prefix.chars().count() > MAX_POSTCODE {
            return Ok(Vec::new());
        }
        let pattern = format!("{}%", bilibi_database::escape_like(prefix));
        let rows = self
            .lookup_rows(
                client,
                &format!(
                    "SELECT DISTINCT postcode FROM geonames_postcodes \
                     WHERE country_iso=$1 AND upper(postcode) LIKE upper($2) \
                     ORDER BY postcode LIMIT {POSTCODE_SEARCH_LIMIT}"
                ),
                &[&iso, &pattern],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get("postcode")).collect())
    }

    /// City names for an address form. Canonical and ASCII names match a
    /// literal prefix, alternate names a literal substring. The candidate set
    /// is the 15 most populous rows before exact duplicate names are removed.
    /// `admin1_code` is GeoNames' raw value, the full `CC.value` identity, or
    /// a division name of the same country; another country's identity matches
    /// nothing.
    pub async fn search_city_names(
        &self,
        db: &Db,
        country_iso: &str,
        query: &str,
        admin1_code: Option<&str>,
    ) -> Result<Vec<String>> {
        self.search_city_names_on(&UnitRead(db), country_iso, query, admin1_code)
            .await
    }

    pub async fn search_city_names_on(
        &self,
        client: &dyn ReadClient,
        country_iso: &str,
        query: &str,
        admin1_code: Option<&str>,
    ) -> Result<Vec<String>> {
        let query = query.trim();
        let Some(iso) = normalize_iso(country_iso) else {
            return Ok(Vec::new());
        };
        if query.chars().count() > MAX_SEARCH {
            return Ok(Vec::new());
        }
        let admin1 = match admin1_code.map(str::trim).filter(|code| !code.is_empty()) {
            None => None,
            Some(code) if code.contains('\0') || code.chars().count() > MAX_ADMIN1_INPUT => {
                return Ok(Vec::new());
            }
            Some(code) => match canonical_admin1_parts(code) {
                Some((code_iso, raw)) if code_iso == iso => Some(raw.to_ascii_uppercase()),
                Some(_) => return Ok(Vec::new()),
                None => match self.resolve_admin1_on(client, Some(&iso), code).await? {
                    Admin1Resolution::Resolved(division) => city_admin1(&division.code, &iso),
                    Admin1Resolution::WrongCountry(_) | Admin1Resolution::Ambiguous(_) => {
                        return Ok(Vec::new());
                    }
                    Admin1Resolution::NotFound => match city_admin1(code, &iso) {
                        Some(raw) if raw.len() <= 20 => Some(raw),
                        _ => return Ok(Vec::new()),
                    },
                },
            },
        };
        let escaped = bilibi_database::escape_like(query);
        let (prefix, contains) = if query.is_empty() {
            (None, None)
        } else {
            (Some(format!("{escaped}%")), Some(format!("%{escaped}%")))
        };
        let rows = self.lookup_rows(client,
                &format!(
                    "SELECT name FROM geonames_cities WHERE country_iso=$1 \
                     AND ($2::text IS NULL OR admin1_code=$2) \
                     AND ($3::text IS NULL OR name ILIKE $3 OR ascii_name ILIKE $3 OR alternate_names ILIKE $4) \
                     ORDER BY population DESC, geoname_id ASC LIMIT {CITY_SEARCH_LIMIT}"
                ),
                &[&iso, &admin1, &prefix, &contains],
            )
            .await?;
        let mut names: Vec<String> = Vec::new();
        for row in &rows {
            let name: String = row.get("name");
            if !names.contains(&name) {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// Exact postcode lookup, the address workflow's locality source. At most
    /// 100 places by name.
    pub async fn lookup_postcode(
        &self,
        db: &Db,
        country_iso: &str,
        postcode: &str,
    ) -> Result<Vec<PostcodeSummary>> {
        self.lookup_postcode_on(&UnitRead(db), country_iso, postcode)
            .await
    }

    pub async fn lookup_postcode_on(
        &self,
        client: &dyn ReadClient,
        country_iso: &str,
        postcode: &str,
    ) -> Result<Vec<PostcodeSummary>> {
        let postcode = postcode.trim();
        let Some(iso) = normalize_iso(country_iso) else {
            return Ok(Vec::new());
        };
        if postcode.is_empty() || postcode.chars().count() > MAX_POSTCODE {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {} FROM geonames_postcodes WHERE country_iso=$1 AND postcode=$2 \
             ORDER BY place_name, id LIMIT {POSTCODE_LOOKUP_LIMIT}",
            PostcodeSummary::COLUMNS
        );
        let rows = self.lookup_rows(client, &sql, &[&iso, &postcode]).await?;
        Ok(rows.iter().map(PostcodeSummary::from_row).collect())
    }

    async fn lookup_rows(
        &self,
        client: &dyn ReadClient,
        statement: &str,
        params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Vec<tokio_postgres::Row>> {
        client.query(statement, params).await
    }

    pub async fn get_city_by_geoname_id(
        &self,
        db: &Db,
        geoname_id: i64,
    ) -> Result<Option<CitySummary>> {
        let Ok(geoname_id) = i32::try_from(geoname_id) else {
            return Ok(None);
        };
        if geoname_id <= 0 {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {} FROM geonames_cities WHERE geoname_id=$1",
            CitySummary::COLUMNS
        );
        let row = db.get().await?.query_opt(&sql, &[&geoname_id]).await?;
        Ok(row.as_ref().map(CitySummary::from_row))
    }
}

/// `LIMIT`/`OFFSET` for a normalised page; both fit i64 by the page bounds.
fn window<S>(n: &Normal<S>) -> (i64, i64) {
    (n.page_size as i64, ((n.page - 1) * n.page_size) as i64)
}

fn admin1_code(code: &str) -> Option<&str> {
    let code = code.trim();
    (!code.is_empty() && code.len() <= 20).then_some(code)
}

fn admin1_choices(divisions: Vec<Admin1Summary>, name_and_code: bool) -> Vec<(String, String)> {
    divisions
        .into_iter()
        .map(|division| {
            let label = if name_and_code {
                format!("{} ({})", division.name, division.code)
            } else {
                division.name
            };
            (label, division.code)
        })
        .collect()
}

fn canonical_admin1_parts(code: &str) -> Option<(String, &str)> {
    let (prefix, suffix) = (code.len() <= 20).then(|| code.split_once('.')).flatten()?;
    let iso = normalize_iso(prefix)?;
    (!suffix.is_empty() && !suffix.chars().any(|c| c.is_whitespace() || c == '.'))
        .then_some((iso, suffix))
}

fn city_admin1(code: &str, iso: &str) -> Option<String> {
    match code.split_once('.') {
        None => Some(code.to_ascii_uppercase()),
        Some((country, raw)) if !raw.is_empty() && country.eq_ignore_ascii_case(iso) => {
            Some(raw.to_ascii_uppercase())
        }
        _ => None,
    }
}

pub(crate) async fn resolve_admin1_using(
    client: &dyn ReadClient,
    country_iso: Option<&str>,
    input: &str,
) -> Result<Admin1Resolution> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().count() > MAX_ADMIN1_INPUT {
        return Ok(Admin1Resolution::NotFound);
    }
    let country = match country_iso.map(str::trim).filter(|c| !c.is_empty()) {
        None => None,
        Some(value) => match normalize_iso(value) {
            Some(iso) => Some(iso),
            None => return Ok(Admin1Resolution::NotFound),
        },
    };
    // Tier 1: exact canonical code match (case-insensitive), e.g. `MY.12` or `my.12`.
    if canonical_admin1_parts(trimmed).is_some() {
        let upper = trimmed.to_ascii_uppercase();
        if let Some(division) = Geonames::admin1_by_code(client, &upper).await? {
            return Ok(match country.as_deref() {
                Some(iso) if division.country_iso != iso => {
                    Admin1Resolution::WrongCountry(division)
                }
                _ => Admin1Resolution::Resolved(division),
            });
        }
    }
    let needle = fold_name(trimmed);
    if let Some(iso) = country {
        let sql = format!(
            "SELECT {} FROM geonames_admin1 WHERE country_iso=$1 ORDER BY name, code LIMIT {MAX_LIST}",
            Admin1Summary::COLUMNS
        );
        let divisions: Vec<Admin1Summary> = client
            .query(&sql, &[&iso])
            .await?
            .iter()
            .map(Admin1Summary::from_row)
            .collect();
        if divisions.is_empty() {
            return Ok(Admin1Resolution::NotFound);
        }
        // Tier 2a: exact folded name or alt_name match within this country.
        let by_name: Vec<Admin1Summary> = divisions
            .iter()
            .filter(|d| matches_folded_name(d, &needle))
            .cloned()
            .collect();
        if !by_name.is_empty() {
            return Ok(single_or_ambiguous(by_name));
        }
        // Tier 2b: exact case-insensitive code suffix within this country (e.g. `12` -> `MY.12`).
        if !trimmed.contains('.') && trimmed.len() <= 20 {
            let by_suffix: Vec<Admin1Summary> = divisions
                .into_iter()
                .filter(|d| {
                    d.code
                        .split_once('.')
                        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case(trimmed))
                })
                .collect();
            if !by_suffix.is_empty() {
                return Ok(single_or_ambiguous(by_suffix));
            }
        }
        return Ok(Admin1Resolution::NotFound);
    }
    // Tier 3: unscoped global name/alt_name match (never guesses bare suffixes).
    if needle.is_empty() {
        return Ok(Admin1Resolution::NotFound);
    }
    let sql = format!(
        "SELECT {} FROM geonames_admin1 ORDER BY code LIMIT {MAX_GLOBAL_ADMIN1}",
        Admin1Summary::COLUMNS
    );
    let matches: Vec<Admin1Summary> = client
        .query(&sql, &[])
        .await?
        .iter()
        .map(Admin1Summary::from_row)
        .filter(|d| matches_folded_name(d, &needle))
        .collect();
    Ok(single_or_ambiguous(matches))
}

fn single_or_ambiguous(mut matches: Vec<Admin1Summary>) -> Admin1Resolution {
    match matches.len() {
        0 => Admin1Resolution::NotFound,
        1 => Admin1Resolution::Resolved(matches.remove(0)),
        _ => Admin1Resolution::Ambiguous(matches),
    }
}

fn matches_folded_name(division: &Admin1Summary, needle: &str) -> bool {
    !needle.is_empty()
        && (fold_name(&division.name) == needle
            || division
                .alt_name
                .as_deref()
                .is_some_and(|alt| fold_name(alt) == needle))
}

/// Case-, diacritic-, typography- and whitespace-normalised key for matching
/// human-readable division names without adding external dependencies.
fn fold_name(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for ch in value.chars().flat_map(char::to_lowercase) {
        if matches!(ch, '\u{0300}'..='\u{036F}') {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        if let Some(folded) = fold_latin(ch) {
            out.push_str(folded);
        } else {
            out.push(ch);
        }
    }
    out
}

fn fold_latin(ch: char) -> Option<&'static str> {
    Some(match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ạ' | 'ả' | 'ấ' | 'ầ' | 'ẩ'
        | 'ẫ' | 'ậ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ð' | 'ď' | 'đ' | 'ḑ' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ǝ' | 'ə' | 'ẹ' | 'ẻ' | 'ẽ' | 'ế'
        | 'ề' | 'ể' | 'ễ' | 'ệ' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'ǧ' => "g",
        'ĥ' | 'ħ' | 'ḩ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ǐ' | 'ỉ' | 'ị' => "i",
        'ĵ' => "j",
        'ķ' | 'ĸ' | 'ǩ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ǒ' | 'ǫ' | 'ǭ' | 'ọ' | 'ỏ'
        | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ớ' | 'ờ' | 'ở' | 'ỡ' | 'ợ' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'þ' => "th",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ǔ' | 'ǖ' | 'ǘ' | 'ǚ'
        | 'ǜ' | 'ụ' | 'ủ' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' | 'ỳ' | 'ỵ' | 'ỷ' | 'ỹ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        '‘' | '’' | 'ʼ' | 'ʻ' | '`' | '´' => "'",
        '–' | '—' | '−' => "-",
        _ => return None,
    })
}

/// Country names and ISO codes from the same catalogue as address forms.
pub struct CountryField;

impl CountryField {
    pub async fn load(geo: &Geonames, db: &Db) -> Result<bilibi_ui::CodedField> {
        let options = geo
            .country_options(db)
            .await?
            .into_iter()
            .map(|(label, iso)| bilibi_ui::Choice::new(label, iso))
            .collect();
        Ok(bilibi_ui::CodedField::new(options))
    }
}
