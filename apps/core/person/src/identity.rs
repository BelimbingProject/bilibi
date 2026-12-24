//! Scope-aware owner APIs shared by pages, account links and agents.
//! Identity and contact reads.
use crate::{contributions::*, model::*, WriteError};
use bilibi_authz::{authorize_key, restrictions_for};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::{PersonProvider, ProofClient, ProofFuture, Scope};
use serde_json::Value;
use tokio_postgres::GenericClient;

pub const SYSTEM_KEY: &str = "platform-orchestrator";

pub(crate) const CONTACT_SEARCH_PATHS: &[&str] = &[
    "work.work_email:list",
    "work.work_phone:list",
    "work.title:list",
    "work.company.name:list",
];

async fn fields(client: &impl GenericClient, scope: &Scope) -> Result<Restrictions> {
    Ok(Restrictions {
        fields: restrictions_for(client, scope, "persons").await?,
        masks: bilibi_authz::fields::masks_for(client, scope, "persons").await?,
    })
}
pub(crate) async fn read_fields(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
) -> Result<Restrictions> {
    Ok(Restrictions {
        fields: bilibi_authz::fields::restricted_read(client, scope)
            .await?
            .remove("persons")
            .unwrap_or_default(),
        masks: bilibi_authz::fields::masks_for_read(client, scope, "persons").await?,
    })
}
pub(crate) async fn raw<C: bilibi_tenancy::ReadClient + ?Sized>(
    client: &C,
    scope: &Scope,
    id: PersonId,
    lock: bool,
) -> Result<Person> {
    let sql = format!(
        "SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND id=$2{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = client
        .query_opt(&sql, &[&scope.tenant(), &id.get()])
        .await?
        .ok_or(Error::NotFound)?;
    Person::from_row(&row)
}
/// Reads a person, including a retired person, on the caller's connection.
pub async fn read(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    id: PersonId,
) -> Result<Person> {
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    let row = client
        .query_opt(
            &format!("SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND id=$2"),
            &[&scope.tenant(), &id.get()],
        )
        .await?
        .ok_or(Error::NotFound)?;
    // Masked contacts keep their partial value, as on every other read.
    let restrictions = read_fields(client, scope).await?;
    Ok(Person::from_row(&row)?.redact(&restrictions))
}
/// [`read`] for a list, with one permission check and one read, in no
/// particular order. A person who no longer exists is left out.
pub async fn read_many(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    ids: &[PersonId],
) -> Result<Vec<Person>> {
    bilibi_authz::authorize_proof(client, scope, VIEW).await?;
    let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
    let rows = client
        .query(
            &format!("SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND id=ANY($2)"),
            &[&scope.tenant(), &ids],
        )
        .await?;
    let restrictions = read_fields(client, scope).await?;
    rows.iter()
        .map(|row| Person::from_row(row).map(|person| person.redact(&restrictions)))
        .collect()
}

pub async fn search(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    query: &Search,
) -> Result<Page> {
    authorize_key(client, scope, LIST).await?;
    query.check()?;
    let masked = fields(client, scope).await?;
    let needle = query.search.trim().to_lowercase();
    let kind = query.kind.map(kind_key);
    // A hidden email/phone must not act as an existence oracle through search.
    let email = !masked.contains("email");
    let phone = !masked.contains("phone");
    type Arg = Box<dyn tokio_postgres::types::ToSql + Sync + Send>;
    let mut args: Vec<Arg> = vec![Box::new(scope.tenant())];
    let mut predicate = "tenant_id=$1".to_owned();
    // A term is a top-level `id = ANY(ARRAY(..))`, never an OR beside the
    // other conditions: the matches are found first through the trigram
    // indexes (migration 008), then only those contacts are read. With `IN`
    // PostgreSQL could walk every contact in name order instead, testing each
    // against the matches until the page filled.
    if !needle.is_empty() {
        // Work data follows owner-contributed Grid paths so Person never
        // reads affiliation/company tables or bypasses their masking. Its
        // statement binds $1 tenant, $2 actor, $3 selected company and $4 the term.
        let work =
            bilibi_grid::query::text_search_sql(client, scope, "persons", CONTACT_SEARCH_PATHS)
                .await?;
        let pattern = format!(
            "%{}%",
            needle
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        args.push(Box::new(scope.user()));
        args.push(Box::new(
            scope.current_company().map(|company| company.get()),
        ));
        args.push(Box::new(needle.clone()));
        args.push(Box::new(email));
        args.push(Box::new(phone));
        args.push(Box::new(pattern));
        predicate.push_str(&format!(" AND id = ANY(ARRAY(SELECT id FROM persons WHERE tenant_id=$1 AND (lower(name) LIKE $7 OR lower(code) LIKE $7 OR ($5 AND lower(email) LIKE $7) OR ($6 AND lower(phone) LIKE $7)) UNION {work}))"));
    }
    args.push(Box::new(query.include_retired));
    let retired = args.len();
    args.push(Box::new(kind));
    let kind = args.len();
    predicate.push_str(&format!(
        " AND (${retired} OR retired_at IS NULL) AND (${kind}::text IS NULL OR kind=${kind})"
    ));
    // Custom field conditions and sort name active fields only; each key and
    // value is a bound parameter. An unknown or archived field, an operator
    // that does not suit it or a value it cannot hold is refused.
    let custom_sort = query.sort.strip_prefix("cf_");
    let active = if query.custom.is_empty() && custom_sort.is_none() {
        Vec::new()
    } else {
        crate::custom::fields()?
            .active(client, scope, crate::custom::RECORD_TYPE)
            .await?
    };
    for filter in &query.custom {
        let definition = active
            .iter()
            .find(|d| d.key == filter.key)
            .ok_or(Error::Invalid)?;
        args.push(Box::new(filter.key.clone()));
        let key = args.len();
        args.push(Box::new(filter.value.trim().to_owned()));
        let condition =
            crate::custom::condition(definition, filter, key, args.len()).ok_or(Error::Invalid)?;
        predicate.push_str(" AND ");
        predicate.push_str(&condition);
    }
    fn binds(args: &[Arg]) -> Vec<&(dyn tokio_postgres::types::ToSql + Sync)> {
        args.iter()
            .map(|arg| arg.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect()
    }
    let count = format!("SELECT count(*) FROM persons WHERE {predicate}");
    let counted = args.len();
    // A search finds every match before it can sort them, so the page
    // statement also says how many there are and the search runs once.
    let total: Option<i64> = if needle.is_empty() {
        Some(client.query_one(&count, &binds(&args)).await?.get(0))
    } else {
        None
    };
    // Only owner-declared sort expressions reach SQL; contacts never sort
    // through a hidden field, and ties retain stable IDs across pages. A
    // custom sort key is bound in the page statement only, so the count above
    // has no unused parameter; contacts without a value come last.
    let direction = if query.descending { "DESC" } else { "ASC" };
    let sort = match custom_sort {
        Some(key) => {
            // Several choices and a record have no order: refused as an
            // unknown field is.
            let definition = active
                .iter()
                .find(|d| d.key == key && crate::custom::sortable(d.kind))
                .ok_or(Error::Invalid)?;
            args.push(Box::new(key.to_owned()));
            format!(
                "{} {direction} NULLS LAST",
                crate::custom::expression(args.len(), definition.kind)
            )
        }
        None => format!(
            "{} {direction}",
            match query.sort.as_str() {
                "code" => "code",
                "kind" => "kind",
                "state" => "(retired_at IS NOT NULL)",
                "created_at" => "created_at",
                _ => "lower(name)",
            }
        ),
    };
    args.push(Box::new(query.page_size));
    let limit = args.len();
    args.push(Box::new((query.page - 1) * query.page_size));
    let offset = args.len();
    let matches = if total.is_none() {
        ",count(*) OVER () AS matches"
    } else {
        ""
    };
    let rows = client
        .query(
            &format!("SELECT {COLUMNS}{matches} FROM persons WHERE {predicate} ORDER BY {sort},id {direction} LIMIT ${limit} OFFSET ${offset}"),
            &binds(&args),
        )
        .await?;
    let total = match (total, rows.first()) {
        (Some(total), _) => total,
        (None, Some(row)) => row.get("matches"),
        (None, None) if query.page <= 1 => 0,
        // Past the last match, no row carries the count.
        (None, None) => client
            .query_one(&count, &binds(&args)[..counted])
            .await?
            .get(0),
    };
    Ok(Page {
        entries: rows
            .iter()
            .map(|r| Person::from_row(r).map(|p| p.redact(&masked)))
            .collect::<Result<_>>()?,
        total,
        page: query.page,
        page_size: query.page_size,
    })
}

/// Exact normalized name/email/phone candidates, never inferred identity.
/// A phone also matches by its canonical international key (`+60 12-345 6789`
/// and `0060123456789`); a national or ambiguous number matches as typed.
/// A supplied restricted criterion is refused rather than silently searching it.
/// Retired records are returned too so their identity/history is not recreated.
pub async fn duplicates(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    query: &DuplicateQuery,
) -> Result<Vec<Person>> {
    bilibi_authz::authorize_proof(client, scope, LIST).await?;
    if !(1..=100).contains(&query.limit) {
        return Err(Error::Invalid);
    }
    let name = optional(&query.name).map(|v| v.to_lowercase());
    let email = optional(&query.email).map(|v| v.to_lowercase());
    let phone = optional(&query.phone);
    if name
        .as_ref()
        .is_some_and(|v| v.chars().count() > 160 || v.contains('\0'))
        || email
            .as_ref()
            .is_some_and(|v| v.len() > 254 || v.contains('\0'))
        || phone
            .as_ref()
            .is_some_and(|v| v.chars().count() > 64 || v.contains('\0'))
        || (name.is_none() && email.is_none() && phone.is_none())
    {
        return Err(Error::Invalid);
    }
    let masked = read_fields(client, scope).await?;
    if (email.is_some() && masked.contains("email"))
        || (phone.is_some() && masked.contains("phone"))
    {
        return Err(Error::Forbidden);
    }
    let except = query.except_id.map(PersonId::get);
    let rows = client.query(&format!("SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND id IS DISTINCT FROM $2 AND (($3::text IS NOT NULL AND lower(name)=$3) OR ($4::text IS NOT NULL AND lower(email)=$4) OR ($5::text IS NOT NULL AND (phone=$5 OR core_person_phone_key(phone)=core_person_phone_key($5)))) ORDER BY lower(name),id LIMIT $6"), &[&scope.tenant(), &except, &name, &email, &phone, &query.limit]).await?;
    rows.iter()
        .map(|r| Person::from_row(r).map(|p| p.redact(&masked)))
        .collect()
}

pub async fn preview(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    input: &PersonInput,
) -> std::result::Result<CreatePreview, WriteError> {
    preview_with_code(client, scope, input, None, &Custom::new()).await
}

/// Preview a person with an optional explicitly chosen fixed code and custom
/// field values (checked against the tenant's person fields, not locked).
pub async fn preview_with_code(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    input: &PersonInput,
    code: Option<&str>,
    custom: &Custom,
) -> std::result::Result<CreatePreview, WriteError> {
    let (input, code, custom) = validate_create_fields(client, scope, input, code, custom).await?;
    let code = if let Some(code) = code {
        if client
            .query_opt(
                "SELECT 1 FROM persons WHERE tenant_id=$1 AND code=$2",
                &[&scope.tenant(), &code],
            )
            .await?
            .is_some()
        {
            return Err(WriteError::Validation(vec![crate::model::error(
                "code",
                "has already been taken",
            )]));
        }
        code
    } else {
        available_code(client, scope.tenant(), &input.name).await?
    };
    Ok(CreatePreview {
        identity: input,
        code,
        custom,
    })
}

pub(crate) async fn validate_create_fields(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    input: &PersonInput,
    code: Option<&str>,
    custom: &Custom,
) -> std::result::Result<(PersonInput, Option<String>, Custom), WriteError> {
    bilibi_authz::authorize_proof(client, scope, CREATE).await?;
    let input = validate(input).map_err(WriteError::Validation)?;
    let masked = Restrictions {
        fields: bilibi_authz::fields::restricted_read(client, scope)
            .await?
            .remove("persons")
            .unwrap_or_default(),
        ..Restrictions::default()
    };
    restricted_input(&input, &masked)?;
    let code = code.map(str::trim).filter(|code| !code.is_empty());
    if let Some(code) = code {
        if code.starts_with("erased-") {
            return Err(WriteError::Validation(vec![crate::model::error(
                "code",
                "must not start with the reserved erased- prefix",
            )]));
        }
        if code.chars().count() > 255 || code.contains('\0') {
            return Err(WriteError::Validation(vec![crate::model::error(
                "code",
                "must contain at most 255 characters and no invalid characters",
            )]));
        }
    }
    let custom = crate::custom::check(client, None, scope, custom, &Custom::new())
        .await?
        .map_err(WriteError::CustomFields)?;
    Ok((
        input,
        code.map(str::to_owned),
        crate::custom::merge(&Custom::new(), &custom),
    ))
}
fn restricted_input(input: &PersonInput, masked: &Restrictions) -> Result<()> {
    if (input.email.is_some() && masked.contains("email"))
        || (input.phone.is_some() && masked.contains("phone"))
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

// Retired identities keep their codes; choose the unsuffixed code when it is
// free, else the suffix after the highest one taken.
pub(crate) async fn available_code(
    client: &dyn bilibi_tenancy::ReadClient,
    tenant: i64,
    name: &str,
) -> Result<String> {
    available_code_matching(client, tenant, name, |_| true).await
}

pub(crate) async fn available_code_for_preview(
    client: &dyn bilibi_agent_api::OperationClient,
    tenant: i64,
    name: &str,
) -> Result<String> {
    available_code_matching(client, tenant, name, |code| {
        client.reserve_preview_value("core.person.code", code)
    })
    .await
}

async fn available_code_matching<C: bilibi_tenancy::ReadClient + ?Sized>(
    client: &C,
    tenant: i64,
    name: &str,
    mut accept: impl FnMut(&str) -> bool,
) -> Result<String> {
    let code = |suffix| bilibi_party::default_code(name, bilibi_party::CodeKind::Person, suffix);
    let unsuffixed = code(1);
    let taken = client
        .query_opt(
            "SELECT 1 FROM persons WHERE tenant_id=$1 AND code=$2",
            &[&tenant, &unsuffixed],
        )
        .await?
        .is_some();
    if !taken && accept(&unsuffixed) {
        return Ok(unsuffixed);
    }
    // Every suffix of one length shares its base (the base shortens as the
    // suffix grows), and those codes sort as their numbers do. So one probe of
    // `persons_code_suffix` per length finds the highest taken, however many
    // people share the base (#591); a number after it is free, and `accept`
    // passes over values this plan already reserved. Gaps below it are not
    // reused.
    for digits in 1..=10u32 {
        let low = if digits == 1 {
            2
        } else {
            10u64.pow(digits - 1)
        };
        let high = 10u64.pow(digits) - 1;
        let first = code(low);
        let prefix = &first[..first.len() - digits as usize];
        let last = code(high);
        let length = i32::try_from(first.len()).map_err(|_| Error::Internal)?;
        let highest = client
            .query_opt(
                r#"SELECT code FROM persons WHERE tenant_id=$1 AND length(code)=$2 AND (code COLLATE "C") BETWEEN $3 AND $4 AND code ~ $5 ORDER BY (code COLLATE "C") DESC LIMIT 1"#,
                &[
                    &tenant,
                    &length,
                    &first,
                    &last,
                    &format!("^{prefix}[0-9]{{{digits}}}$"),
                ],
            )
            .await?
            .map(|row| row.get::<_, String>(0)[prefix.len()..].parse::<u64>())
            .transpose()
            .map_err(|_| Error::Internal)?;
        for suffix in highest.map_or(low, |n| n + 1)..=high {
            let candidate = code(suffix);
            if accept(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(Error::Internal)
}

pub(crate) async fn lock_code_allocation(client: &impl GenericClient, tenant: i64) -> Result<()> {
    client
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('person-code-' || $1::text,0))",
            &[&tenant.to_string()],
        )
        .await?;
    Ok(())
}

async fn insert(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    input: PersonInput,
    system: Option<&'static str>,
    explicit_code: Option<String>,
    custom: Custom,
) -> Result<Person> {
    lock_code_allocation(tx.sql(), tenant).await?;
    let code = match explicit_code {
        Some(code) => code,
        None => available_code(tx.sql(), tenant, &input.name).await?,
    };
    let person = tx.mutate(move |sql| Box::pin(async move {
        let custom = Value::Object(custom);
        let row = sql.query_one(&format!("INSERT INTO persons(tenant_id,name,kind,email,phone,system_key,code,custom_fields) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING {COLUMNS}"), &[&tenant, &input.name, &kind_key(input.kind), &input.email, &input.phone, &system, &code, &custom]).await?;
        let person = Person::from_row(&row)?;
        let change = Change { kind: "person".into(), id: person.id.get(), old: Value::Null, new: person.json() };
        Ok((person, vec![change]))
    })).await?;
    crate::publish(tx, tenant, person.id);
    Ok(person)
}
/// Account provisioning by a named system principal, composed in the caller's
/// audited transaction. The caller has authorized the creation itself.
pub async fn provision(
    tx: &mut MutationTransaction<'_>,
    input: &PersonInput,
) -> std::result::Result<Person, WriteError> {
    if tx.context().actor.kind != "system" {
        return Err(Error::Forbidden.into());
    }
    let input = validate(input).map_err(WriteError::Validation)?;
    let tenant = tx.context().tenant;
    Ok(insert(tx, tenant, input, None, None, Custom::new()).await?)
}
/// Provision a fresh Person for an unlinked staff account during desk
/// assignment in the acting administrator's audited transaction. Requires both
/// `admin.user.desk.manage` and `admin.user.update` in `scope`, so standard
/// Tenant Admins can seat an unlinked staff account without holding
/// `admin.person.create`, while unauthorized callers still fail closed. The
/// platform operator's tenant-setup scope (ADR 36) holds no account update in
/// the tenant; Core User admits it only for the operator's own sign-in there.
pub async fn provision_for_staff_desk(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &PersonInput,
) -> std::result::Result<Person, WriteError> {
    check_context(tx, scope)?;
    bilibi_authz::authorize_proof(tx.sql(), scope, "admin.user.desk.manage").await?;
    if scope.setup_operator().is_none() {
        bilibi_authz::authorize_proof(tx.sql(), scope, "admin.user.update").await?;
    }
    lock_code_allocation(tx.sql(), scope.tenant()).await?;
    let input = validate(input).map_err(WriteError::Validation)?;
    Ok(insert(tx, scope.tenant(), input, None, None, Custom::new()).await?)
}
pub async fn create(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &PersonInput,
) -> std::result::Result<Person, WriteError> {
    create_with_code(tx, scope, input, None, &Custom::new()).await
}

/// Create with an explicit code, or allocate a short default when omitted,
/// and custom field values checked on this transaction (a changed pick-list
/// code held until commit).
pub async fn create_with_code(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    input: &PersonInput,
    code: Option<&str>,
    custom: &Custom,
) -> std::result::Result<Person, WriteError> {
    check_context(tx, scope)?;
    lock_code_allocation(tx.sql(), scope.tenant()).await?;
    let input = preview_with_code(tx.sql(), scope, input, code, &Custom::new()).await?;
    let custom = crate::custom::check(tx.sql(), Some(tx.sql()), scope, custom, &Custom::new())
        .await?
        .map_err(WriteError::CustomFields)?;
    let masked = fields(tx.sql(), scope).await?;
    Ok(insert(
        tx,
        scope.tenant(),
        input.identity,
        None,
        Some(input.code),
        crate::custom::merge(&Custom::new(), &custom),
    )
    .await?
    .redact(&masked))
}
/// Change a person in the caller's audited transaction (`update_person`):
/// the owner's `UPDATE` check, version, validation, field restrictions,
/// custom fields and audit, written as one `Change` of that transaction.
pub async fn update(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: PersonId,
    update: &Update,
) -> std::result::Result<Person, WriteError> {
    check_context(tx, scope)?;
    let (old, input, masked) = prepare_update(tx.sql(), scope, id, update, true).await?;
    let custom = crate::custom::check(tx.sql(), Some(tx.sql()), scope, &update.custom, &old.custom)
        .await?
        .map_err(WriteError::CustomFields)?;
    let custom = Value::Object(crate::custom::merge(&old.custom, &custom));
    let tenant = scope.tenant();
    let person = tx.mutate(move |sql| Box::pin(async move {
        let row = sql.query_one(&format!("UPDATE persons SET name=$3,kind=$4,email=$5,phone=$6,custom_fields=$7,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id.get(), &input.name, &kind_key(input.kind), &input.email, &input.phone, &custom]).await?;
        let person = Person::from_row(&row)?;
        let change = Change { kind: "person".into(), id: id.get(), old: old.json(), new: person.json() };
        Ok((person, vec![change]))
    })).await?;
    crate::publish(tx, scope.tenant(), person.id);
    Ok(person.redact(&masked))
}
async fn prepare_update(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    id: PersonId,
    update: &Update,
    lock: bool,
) -> std::result::Result<(Person, PersonInput, Restrictions), WriteError> {
    bilibi_authz::authorize_proof(client, scope, UPDATE).await?;
    let masked = read_fields(client, scope).await?;
    let old = raw(client, scope, id, lock).await?;
    let mut input =
        validate_keeping(&update.identity, old.phone.as_deref()).map_err(WriteError::Validation)?;
    restricted_input(&input, &masked)?;
    if old.version != update.version {
        return Err(Error::stale(old.version).into());
    }
    if old.retired_at.is_some() {
        return Err(WriteError::Retired);
    }
    if old.system_key.is_some() && input.kind != PersonKind::Agent {
        return Err(WriteError::SystemIdentity);
    }
    if masked.contains("email") {
        input.email.clone_from(&old.email);
    }
    if masked.contains("phone") {
        input.phone.clone_from(&old.phone);
    }
    Ok((old, input, masked))
}
/// What `update` would do (`preview_update_person`), on the caller's read
/// connection or transaction: the person before, the identity it would store,
/// and its custom values after the patch. Locks and writes nothing.
pub async fn preview_update(
    client: &dyn bilibi_tenancy::ReadClient,
    scope: &Scope,
    id: PersonId,
    update: &Update,
) -> std::result::Result<(Person, PersonInput, Custom), WriteError> {
    let (old, mut input, masked) = prepare_update(client, scope, id, update, false).await?;
    let custom = crate::custom::check(client, None, scope, &update.custom, &old.custom)
        .await?
        .map_err(WriteError::CustomFields)?;
    let custom = crate::custom::merge(&old.custom, &custom);
    if masked.contains("email") {
        input.email = None;
    }
    if masked.contains("phone") {
        input.phone = None;
    }
    Ok((old.redact(&masked), input, custom))
}
pub async fn preview_retire(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: PersonId,
    version: i64,
) -> std::result::Result<Person, WriteError> {
    authorize_key(client, scope, RETIRE).await?;
    let person = raw(client, scope, id, false).await?;
    if person.version != version {
        return Err(Error::stale(person.version).into());
    }
    if person.system_key.is_some() {
        return Err(WriteError::SystemIdentity);
    }
    if person.retired_at.is_some() {
        return Err(WriteError::Retired);
    }
    Ok(person.redact(&fields(client, scope).await?))
}
/// Identity retirement retains contacts, foreign keys and history. It is not an
/// HR employment lifecycle and cannot remove the platform's system identity.
pub async fn retire(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: PersonId,
    version: i64,
) -> std::result::Result<Person, WriteError> {
    check_context(tx, scope)?;
    authorize_key(tx.sql(), scope, RETIRE).await?;
    let old = raw(tx.sql(), scope, id, true).await?;
    if old.version != version {
        return Err(Error::stale(old.version).into());
    }
    if old.system_key.is_some() {
        return Err(WriteError::SystemIdentity);
    }
    if old.retired_at.is_some() {
        return Err(WriteError::Retired);
    }
    let masked = fields(tx.sql(), scope).await?;
    let tenant = scope.tenant();
    let person = tx.mutate(move |sql| Box::pin(async move {
        let row = sql.query_one(&format!("UPDATE persons SET retired_at=now(),version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id.get()]).await?;
        let person = Person::from_row(&row)?;
        let change = Change { kind: "person".into(), id: id.get(), old: old.json(), new: person.json() };
        Ok((person, vec![change]))
    })).await?;
    crate::publish(tx, scope.tenant(), person.id);
    Ok(person.redact(&masked))
}

pub(crate) async fn preview_import_undo(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: PersonId,
    version: i64,
) -> std::result::Result<Person, WriteError> {
    authorize_key(client, scope, IMPORT).await?;
    let person = raw(client, scope, id, false).await?;
    if person.version != version {
        return Err(Error::stale(person.version).into());
    }
    if person.system_key.is_some() {
        return Err(WriteError::SystemIdentity);
    }
    Ok(person.redact(&fields(client, scope).await?))
}

/// Remove one untouched Person whose import undo claim is held in the same
/// transaction. Any record that now refers to it is left in place.
pub(crate) async fn undo_import(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: PersonId,
    version: i64,
) -> std::result::Result<(), WriteError> {
    check_context(tx, scope)?;
    authorize_key(tx.sql(), scope, IMPORT).await?;
    let old = raw(tx.sql(), scope, id, true).await?;
    if old.version != version {
        return Err(Error::stale(old.version).into());
    }
    if old.system_key.is_some() {
        return Err(WriteError::SystemIdentity);
    }
    let tenant = scope.tenant();
    tx.mutate(move |sql| Box::pin(async move {
        match sql.query_opt(&format!("DELETE FROM persons WHERE tenant_id=$1 AND id=$2 AND version=$3 RETURNING {COLUMNS}"), &[&tenant, &id.get(), &version]).await {
            Ok(Some(_)) => {}
            Ok(None) => return Err(Error::Conflict),
            Err(error) if error.code() == Some(&tokio_postgres::error::SqlState::FOREIGN_KEY_VIOLATION) => {
                return Err(Error::refused("Another record now uses this contact, so it was left alone."));
            }
            Err(error) => return Err(error.into()),
        }
        Ok(((), vec![Change { kind: "person".into(), id: id.get(), old: old.json(), new: Value::Null }]))
    })).await?;
    crate::publish(tx, tenant, id);
    Ok(())
}
pub(crate) fn check_context(tx: &MutationTransaction<'_>, scope: &Scope) -> Result<()> {
    let context = tx.context();
    if context.tenant != scope.tenant()
        || context.actor.kind != "user"
        || context.actor.id != scope.user().to_string()
    {
        return Err(Error::Forbidden);
    }
    Ok(())
}

/// Explicit, idempotent operator provisioning. Does not bind an account,
/// create credentials or grant any Authz system-principal capability.
pub async fn ensure_platform_orchestrator(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
) -> std::result::Result<(Person, bool), WriteError> {
    check_context(tx, scope)?;
    authorize_key(tx.sql(), scope, SYSTEM_MANAGE).await?;
    bilibi_tenancy::prove_operator(tx.sql(), scope).await?;
    tx.sql()
        .execute(
            "SELECT pg_advisory_xact_lock(hashtextextended('person-platform-orchestrator',0))",
            &[],
        )
        .await
        .map_err(Error::from)?;
    // Moving the operator marker does not manufacture a replacement identity.
    // An explicit reconciliation must move the original with its references.
    if let Some(row) = tx
        .sql()
        .query_opt(
            "SELECT tenant_id FROM persons WHERE system_key=$1",
            &[&SYSTEM_KEY],
        )
        .await
        .map_err(Error::from)?
    {
        if row.get::<_, i64>(0) != scope.tenant() {
            return Err(WriteError::SystemIdentity);
        }
    }
    let masked = fields(tx.sql(), scope).await?;
    if let Some(row) = tx
        .sql()
        .query_opt(
            &format!("SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND system_key=$2"),
            &[&scope.tenant(), &SYSTEM_KEY],
        )
        .await
        .map_err(Error::from)?
    {
        return Ok((Person::from_row(&row)?.redact(&masked), false));
    }
    let input = PersonInput {
        name: "Lara Example".into(),
        kind: PersonKind::Agent,
        email: None,
        phone: None,
    };
    Ok((
        insert(
            tx,
            scope.tenant(),
            input,
            Some(SYSTEM_KEY),
            None,
            Custom::new(),
        )
        .await?
        .redact(&masked),
        true,
    ))
}

async fn binding_person(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: PersonId,
    lock: bool,
) -> Result<Person> {
    let person = raw(client, scope, id, lock).await?;
    if person.retired_at.is_some() || person.system_key.is_some() {
        return Err(Error::Forbidden);
    }
    Ok(person)
}

/// Checks whether a Person can be linked to an account without locking them.
pub async fn check_account_binding(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    id: PersonId,
) -> Result<()> {
    binding_person(client, scope, id, false).await?;
    Ok(())
}

/// Locks a Person for account binding on a caller-owned transaction without
/// requiring a `MutationTransaction` (used by plan-level lock ordering).
pub async fn lock_for_account_binding_on(
    tx: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
    id: PersonId,
) -> Result<()> {
    binding_person(tx, scope, id, true).await?;
    Ok(())
}

/// Proves the same binding eligibility under a lock held through the write.
pub async fn lock_for_account_binding<'tx>(
    tx: &'tx MutationTransaction<'_>,
    scope: &Scope,
    id: PersonId,
) -> Result<BindingIdentity<'tx>> {
    check_context(tx, scope)?;
    let person = binding_person(tx.sql(), scope, id, true).await?;
    Ok(BindingIdentity {
        id,
        tenant: scope.tenant(),
        kind: person.kind,
        transaction: std::marker::PhantomData,
    })
}
#[derive(Debug)]
pub struct BindingIdentity<'tx> {
    id: PersonId,
    tenant: i64,
    kind: PersonKind,
    transaction: std::marker::PhantomData<&'tx ()>,
}
impl BindingIdentity<'_> {
    pub fn id(&self) -> PersonId {
        self.id
    }
    pub fn kind(&self) -> PersonKind {
        self.kind
    }
    pub fn tenant(&self) -> i64 {
        self.tenant
    }
}

const LIVE_ACCOUNT_PERSON: &str = "SELECT id FROM persons WHERE tenant_id=$1 AND id=$2 AND retired_at IS NULL AND system_key IS NULL";

/// Authentication-edge read for the account binder (K9): whether a linked
/// Person still stands, on the caller's connection and before any Scope
/// exists. A retired identity, a cross-tenant or missing id and the protected
/// system identity all answer `false`; the caller freezes the account. This
/// grants nothing and returns no contact data.
pub async fn account_standing(client: &dyn ProofClient, tenant: i64, id: PersonId) -> Result<bool> {
    if tenant <= 0 {
        return Err(Error::Unauthorized);
    }
    Ok(client
        .query_opt(LIVE_ACCOUNT_PERSON, &[&tenant, &id.get()])
        .await?
        .is_some())
}

pub async fn hold_account_standing(
    tx: &tokio_postgres::Transaction<'_>,
    scope: &Scope,
) -> Result<()> {
    if let Some(person) = scope.actor().person() {
        if !hold_account_person(tx, scope.tenant(), person).await? {
            return Err(Error::Unauthorized);
        }
    }
    Ok(())
}

pub async fn hold_account_person(
    tx: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    person: PersonId,
) -> Result<bool> {
    Ok(tx
        .query_opt(
            &format!("{LIVE_ACCOUNT_PERSON} FOR SHARE"),
            &[&tenant, &person.get()],
        )
        .await?
        .is_some())
}

/// Base's sealed proof service calls the owner on its current connection.
pub struct Provider;
impl PersonProvider for Provider {
    fn prove<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: PersonId,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            client
                .query_opt(
                    "SELECT id FROM persons WHERE tenant_id=$1 AND id=$2 AND retired_at IS NULL",
                    &[&scope.tenant(), &id.get()],
                )
                .await?
                .map(|_| ())
                .ok_or(Error::NotFound)
        })
    }
}

impl crate::PersonService {
    /// Update a provisioned person's contact in the provisioning owner's system
    /// transaction. Like provision_in, the caller proves ownership and authority.
    pub async fn update_provisioned_contact_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        id: PersonId,
        name: &str,
        email: &str,
    ) -> Result<()> {
        if tx.context().actor.kind != "system" {
            return Err(Error::Forbidden);
        }
        let tenant = tx.context().tenant;
        let row = tx.sql().query_opt(&format!("SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND id=$2 AND retired_at IS NULL AND system_key IS NULL FOR UPDATE"), &[&tenant, &id.get()]).await?.ok_or(Error::Forbidden)?;
        let old = Person::from_row(&row)?;
        let input = validate_keeping(
            &PersonInput {
                name: name.into(),
                kind: old.kind,
                email: Some(email.into()),
                phone: old.phone.clone(),
            },
            old.phone.as_deref(),
        )
        .map_err(|_| Error::Invalid)?;
        tx.mutate(move |sql| Box::pin(async move {
            let row = sql.query_one(&format!("UPDATE persons SET name=$3,email=$4,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"), &[&tenant, &id.get(), &input.name, &input.email]).await?;
            let person = Person::from_row(&row)?;
            Ok(((), vec![Change { kind: "person".into(), id:id.get(), old:old.json(), new:person.json() }]))
        })).await?;
        crate::publish(tx, tenant, id);
        Ok(())
    }
}
