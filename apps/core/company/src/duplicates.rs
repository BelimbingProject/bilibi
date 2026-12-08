//! Company duplicate candidates.
use crate::organisation::trimmed;
use crate::{policy, CompanyService, FieldError, NewCompany};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::{ReadClient, Scope};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DuplicateQuery {
    pub name: Option<String>,
    pub website: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub registration_number: Option<String>,
    pub except_id: Option<i64>,
    pub limit: i64,
}
impl Default for DuplicateQuery {
    fn default() -> Self {
        Self {
            name: None,
            website: None,
            email: None,
            phone: None,
            registration_number: None,
            except_id: None,
            limit: 10,
        }
    }
}
impl DuplicateQuery {
    fn fields(&self) -> [(&'static str, Option<&str>, usize); 5] {
        [
            ("name", self.name.as_deref(), 160),
            ("website", self.website.as_deref(), 255),
            ("email", self.email.as_deref(), 254),
            ("phone", self.phone.as_deref(), 64),
            (
                "registration_number",
                self.registration_number.as_deref(),
                255,
            ),
        ]
    }

    pub(super) fn uses_restricted_field(&self, restricted: &HashSet<String>) -> bool {
        self.fields()
            .into_iter()
            .any(|(field, value, _)| value.is_some() && restricted.contains(field))
    }
}
impl From<&NewCompany> for DuplicateQuery {
    fn from(new: &NewCompany) -> Self {
        Self {
            name: Some(new.name.trim().to_owned()),
            website: trimmed(&new.website),
            email: trimmed(&new.email),
            phone: trimmed(&new.phone),
            registration_number: trimmed(&new.registration_number),
            limit: 100,
            ..Self::default()
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DuplicateCandidate {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub score: f64,
    /// Field names only: values are never disclosed by a match.
    pub matched_facts: Vec<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CreateAnyway {
    pub candidate_ids: Vec<i64>,
    pub reason: String,
}
impl CompanyService {
    /// Finds scored candidates under list access on the caller's connection.
    /// Restricted query fields are refused; matching never exposes their values.
    pub async fn duplicates(
        &self,
        db: &mut Db,
        scope: &Scope,
        query: &DuplicateQuery,
    ) -> Result<Vec<DuplicateCandidate>> {
        let pooled = db.get_mut().await?;
        let client: &mut tokio_postgres::Client = pooled;
        let tx = client.transaction().await?;
        let result = duplicates(&tx, scope, query).await;
        settle(tx, result).await
    }
    pub async fn create_matches(
        &self,
        db: &mut Db,
        scope: &Scope,
        new: &NewCompany,
    ) -> Result<CreateMatches> {
        let pooled = db.get_mut().await?;
        let client: &mut tokio_postgres::Client = pooled;
        let tx = client.transaction().await?;
        let result = create_matches(&tx, scope, new).await;
        settle(tx, result).await
    }
}
/// Ends the transaction a pooled caller opened so matching runs under its
/// statement timeout: committed, so a capability decision is logged,
/// unless the database itself failed.
pub(crate) async fn settle<T>(tx: tokio_postgres::Transaction<'_>, result: Result<T>) -> Result<T> {
    if !matches!(result, Err(Error::Database(_))) {
        tx.commit().await?;
    }
    result
}
fn trigrams(value: &str) -> BTreeSet<String> {
    let padded: Vec<char> = format!("  {value} ").chars().collect();
    padded.windows(3).map(|s| s.iter().collect()).collect()
}
fn tokens(value: &str, ignored: &BTreeSet<String>) -> Vec<String> {
    value
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty() && !ignored.contains(*s))
        .map(str::to_owned)
        .collect()
}
fn strings(value: &serde_json::Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(|s| s.trim().to_lowercase()))
        .collect()
}
pub async fn duplicates(
    client: &dyn ReadClient,
    scope: &Scope,
    query: &DuplicateQuery,
) -> Result<Vec<DuplicateCandidate>> {
    crate::setup::refuse(scope)?;
    bilibi_authz::authorize_proof(client, scope, crate::LIST).await?;
    find(client, scope, query).await
}

/// A company an exact match names, with the version an update needs.
#[derive(Clone, Debug, Serialize)]
pub struct ExactMatch {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub version: i64,
}

fn registration_key(text: &str) -> String {
    text.chars()
        .filter(|character| character.is_alphanumeric())
        .collect::<String>()
        .to_uppercase()
}

/// A name ignoring case, punctuation, spacing and how Sdn Bhd is spelled.
fn name_key(name: &str) -> String {
    registration_key(name)
        .replace("SENDIRIAN", "SDN")
        .replace("BERHAD", "BHD")
}

pub(crate) fn match_keys(input: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let text = |field: &str| input.get(field).and_then(|value| value.as_str());
    [
        ("name", text("name").map(name_key)),
        (
            "registration_number",
            text("registration_number").map(registration_key),
        ),
    ]
    .into_iter()
    .filter_map(|(field, key)| Some(format!("{field}:{}", key.filter(|key| !key.is_empty())?)))
    .collect()
}

/// Companies with this registration number or this name (see [`match_keys`]).
/// An empty or restricted field matches nothing. At most two are read so a
/// caller can tell "one" from "more than one".
pub async fn exact(
    client: &dyn ReadClient,
    scope: &Scope,
    name: &str,
    registration_number: &str,
) -> Result<Vec<ExactMatch>> {
    crate::setup::refuse(scope)?;
    bilibi_authz::authorize_proof(client, scope, crate::LIST).await?;
    if [name, registration_number]
        .iter()
        .any(|text| text.chars().count() > 255 || text.contains('\0'))
    {
        return Err(Error::Invalid);
    }
    let restricted = crate::field_contributions::effective_restrictions_read(client, scope).await?;
    let visible = |field: &str, key: String| {
        if restricted.contains(field) {
            String::new()
        } else {
            key
        }
    };
    let name = visible("name", name_key(name));
    let registration = visible("registration_number", registration_key(registration_number));
    let rows = client
        .query(
            "SELECT id,name,status,version FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND (($2<>'' AND registration_key=$2) OR ($3<>'' AND replace(replace(regexp_replace(upper(name),'[^[:alnum:]]','','g'),'SENDIRIAN','SDN'),'BERHAD','BHD')=$3)) ORDER BY id LIMIT 2",
            &[&scope.tenant(), &registration, &name],
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| ExactMatch {
            id: row.get(0),
            name: row.get(1),
            status: row.get(2),
            version: row.get(3),
        })
        .collect())
}

pub(super) async fn can_list(client: &dyn ReadClient, scope: &Scope) -> Result<bool> {
    match bilibi_authz::authorize_proof(client, scope, crate::LIST).await {
        Ok(()) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(error) => Err(error),
    }
}

/// What a create path learns about likely duplicates under its own authority:
/// the scored candidates only for a caller who may list companies.
#[derive(Clone, Debug)]
pub struct CreateMatches {
    pub candidates: Option<Vec<DuplicateCandidate>>,
    pub likely: bool,
}
/// Duplicate suggestions for a create on the caller's connection. Create
/// access is required; candidate identities also require list access.
pub async fn create_matches(
    client: &dyn ReadClient,
    scope: &Scope,
    new: &NewCompany,
) -> Result<CreateMatches> {
    bilibi_authz::authorize_proof(client, scope, crate::CREATE).await?;
    let found = find(client, scope, &DuplicateQuery::from(new)).await?;
    Ok(CreateMatches {
        likely: !found.is_empty(),
        candidates: if can_list(client, scope).await? {
            Some(found)
        } else {
            None
        },
    })
}

/// The longest each matching statement may run for a caller with no
/// statement timeout of its own.
const MATCH_TIMEOUT: &str = "1000ms";
/// The most distinct name words read for candidates, longest first. With
/// the all-common read and the scoring read, matching runs at most
/// `MATCH_WORDS + 2` statements under [`MATCH_TIMEOUT`].
const MATCH_WORDS: usize = 8;

async fn find(
    client: &dyn ReadClient,
    scope: &Scope,
    query: &DuplicateQuery,
) -> Result<Vec<DuplicateCandidate>> {
    if !(1..=100).contains(&query.limit) || query.except_id.is_some_and(|id| id <= 0) {
        return Err(Error::Invalid);
    }
    let restricted = crate::field_contributions::effective_restrictions_read(client, scope).await?;
    if query.uses_restricted_field(&restricted) {
        return Err(Error::Forbidden);
    }
    if query.fields().into_iter().any(|(_, value, max)| {
        value.is_some_and(|value| value.chars().count() > max || value.contains('\0'))
    }) {
        return Err(Error::Invalid);
    }
    let threshold = policy::get(client, scope, "company.duplicates.threshold")
        .await?
        .as_f64()
        .ok_or(Error::Internal)?;
    let ignored = strings(&policy::get(client, scope, "company.duplicates.ignored_words").await?);
    let public =
        strings(&policy::get(client, scope, "company.duplicates.public_mail_domains").await?);
    let name_tokens = tokens(query.name.as_deref().unwrap_or_default(), &ignored);
    // Use the same PostgreSQL expressions as the stored generated columns.
    let keys = client.query_opt("SELECT regexp_replace(regexp_replace(lower(btrim(COALESCE($1::text,''))), '^([a-z][a-z0-9+.-]*://)?(www\\.)?', ''), '[/:?#].*$', ''), lower(split_part(btrim(COALESCE($2::text,'')), '@', 2)), regexp_replace(COALESCE($3::text,''), '[^0-9]', '', 'g'), upper(regexp_replace(COALESCE($4::text,''), '[^[:alnum:]]', '', 'g'))", &[&query.website, &query.email, &query.phone, &query.registration_number]).await?.ok_or(Error::Internal)?;
    let host: String = keys.get(0);
    let domain: String = keys.get(1);
    let domain = if public.contains(&domain) {
        String::new()
    } else {
        domain
    };
    let phone: String = keys.get(2);
    let phone = if phone.len() < 7 {
        String::new()
    } else {
        phone
    };
    let registration: String = keys.get(3);
    // A create under `require_reason` runs this inside the tenant lock: a
    // caller with no statement timeout gets MATCH_TIMEOUT for each matching
    // statement, set and restored transaction-locally. Outside a transaction
    // this does nothing, so every pooled caller in this crate opens one.
    let bounded: bool = client
        .query_opt(
            "SELECT CASE WHEN current_setting('statement_timeout')='0' THEN set_config('statement_timeout',$1,true) IS NOT NULL ELSE false END",
            &[&MATCH_TIMEOUT],
        )
        .await?
        .ok_or(Error::Internal)?
        .get(0);
    // Name candidates come from bounded, indexed reads only. Each of the
    // MATCH_WORDS longest distinct words takes at most 201 of the tenant's
    // companies in id order, as its own statement so PostgreSQL plans it
    // with that word's frequency; a word with more is common ("trading",
    // "services") and picks no candidate alone. When two or more words are
    // common, or every word is, the companies holding all the common words
    // join the pool too, again at most 200: a misspelt distinctive word
    // beside common ones ("Zenith" for "Zenth Trading Services") still finds
    // its company. The overlap sort then runs on that bounded pool, never on
    // every company sharing one word.
    const WORD: &str = "SELECT id FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND id IS DISTINCT FROM $2 AND name_tokens @> $3::text[] ORDER BY id LIMIT 201";
    let mut words: Vec<&String> = name_tokens
        .iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    words.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
    words.truncate(MATCH_WORDS);
    let mut pool = BTreeSet::new();
    let mut common: Vec<String> = Vec::new();
    for word in &words {
        let ids = client
            .query(WORD, &[&scope.tenant(), &query.except_id, &vec![*word]])
            .await?;
        if ids.len() > 200 {
            common.push((*word).clone());
        } else {
            pool.extend(ids.iter().map(|row| row.get::<_, i64>(0)));
        }
    }
    if common.len() > 1 || (!common.is_empty() && common.len() == words.len()) {
        let ids = client
            .query(WORD, &[&scope.tenant(), &query.except_id, &common])
            .await?;
        pool.extend(ids.iter().take(200).map(|row| row.get::<_, i64>(0)));
    }
    let pool: Vec<i64> = pool.into_iter().collect();
    let rows = client.query("WITH names AS (SELECT id FROM companies WHERE tenant_id=$1 AND id = ANY($8::bigint[]) ORDER BY cardinality(ARRAY(SELECT unnest(name_tokens) INTERSECT SELECT unnest($3::text[]))) DESC, id LIMIT 200), exact AS (SELECT id FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND id IS DISTINCT FROM $2 AND (($4<>'' AND website_host=$4) OR ($5<>'' AND email_domain=$5) OR ($6<>'' AND phone_digits=$6) OR ($7<>'' AND registration_key=$7)) ORDER BY CASE WHEN $7<>'' AND registration_key=$7 THEN 1.0 WHEN ($4<>'' AND website_host=$4) OR ($5<>'' AND email_domain=$5) THEN 0.9 ELSE 0.85 END DESC,id LIMIT 100) SELECT id,name,status,website_host,email_domain,phone_digits,registration_key FROM companies WHERE tenant_id=$1 AND id IN (SELECT id FROM names UNION SELECT id FROM exact)", &[&scope.tenant(), &query.except_id, &name_tokens, &host, &domain, &phone, &registration, &pool]).await?;
    if bounded {
        client
            .query_opt("SELECT set_config('statement_timeout','0',true)", &[])
            .await?;
    }
    let grams = trigrams(&name_tokens.join(" "));
    let mut candidates = Vec::new();
    for row in rows {
        let mut score: f64 = 0.0;
        let mut facts = Vec::new();
        for (field, key, weight) in [
            ("website", &host, 0.9),
            ("email", &domain, 0.9),
            ("phone", &phone, 0.85),
            ("registration_number", &registration, 1.0),
        ] {
            let column = match field {
                "website" => "website_host",
                "email" => "email_domain",
                "phone" => "phone_digits",
                _ => "registration_key",
            };
            if !key.is_empty() && row.get::<_, String>(column) == *key {
                score = score.max(weight);
                facts.push(field.to_owned());
            }
        }
        let name: String = row.get("name");
        if !name_tokens.is_empty() {
            let other = trigrams(&tokens(&name, &ignored).join(" "));
            let similarity = grams.intersection(&other).count() as f64
                / grams.union(&other).count().max(1) as f64;
            if similarity >= threshold {
                facts.push("name".into());
            }
            score = score.max(similarity);
        }
        if score >= threshold {
            candidates.push(DuplicateCandidate {
                id: row.get("id"),
                name,
                status: row.get("status"),
                score,
                matched_facts: facts,
            });
        }
    }
    candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    candidates.truncate(query.limit as usize);
    Ok(candidates)
}

pub(super) async fn requires_reason(client: &dyn ReadClient, scope: &Scope) -> Result<bool> {
    Ok(policy::get(client, scope, "company.duplicates.on_create").await? == "require_reason")
}

pub(super) fn reason_storage_error(reason: &str) -> Option<FieldError> {
    reason.contains('\0').then(|| {
        FieldError::new(
            "create_anyway",
            "The reason must not contain a NUL character.",
        )
    })
}

pub async fn check_create(
    client: &dyn ReadClient,
    scope: &Scope,
    new: &NewCompany,
    preview_matches: Option<&CreateMatches>,
) -> Result<Vec<FieldError>> {
    if let Some(anyway) = &new.create_anyway {
        if anyway.candidate_ids.len() > 100 || anyway.candidate_ids.iter().any(|id| *id <= 0) {
            return Ok(vec![FieldError::new(
                "create_anyway",
                "Give a reason of 1–500 characters and review the matching companies.",
            )]);
        }
    }
    let require_reason = requires_reason(client, scope).await?;
    let fresh;
    let matches = match preview_matches {
        Some(matches) => Some(matches),
        None if require_reason
            || new
                .create_anyway
                .as_ref()
                .is_some_and(|anyway| !anyway.candidate_ids.is_empty()) =>
        {
            fresh = create_matches(client, scope, new).await?;
            Some(&fresh)
        }
        None => None,
    };
    let review_required = require_reason && matches.is_some_and(|matches| matches.likely);
    let Some(anyway) = &new.create_anyway else {
        return Ok(if review_required {
            vec![FieldError::new(
                "create_anyway",
                "Matching companies exist. Review them and give a reason to create another company.",
            )]
        } else {
            Vec::new()
        });
    };
    let allowed = match matches {
        Some(matches) if require_reason && !matches.likely => false,
        Some(matches) => match &matches.candidates {
            None => anyway.candidate_ids.is_empty(),
            Some(visible) if require_reason => {
                visible.len() == anyway.candidate_ids.len()
                    && visible
                        .iter()
                        .all(|candidate| anyway.candidate_ids.contains(&candidate.id))
            }
            Some(visible) => anyway
                .candidate_ids
                .iter()
                .all(|id| visible.iter().any(|candidate| candidate.id == *id)),
        },
        None => anyway.candidate_ids.is_empty(),
    };
    if !allowed {
        return Ok(vec![FieldError::new(
            "create_anyway",
            "The matching companies changed. Check them again before creating.",
        )]);
    }
    if let Some(error) = reason_storage_error(&anyway.reason) {
        return Ok(vec![error]);
    }
    if !(1..=500).contains(&anyway.reason.trim().chars().count()) {
        return Ok(vec![FieldError::new(
            "create_anyway",
            "The reason must be 1–500 characters.",
        )]);
    }
    Ok(Vec::new())
}
