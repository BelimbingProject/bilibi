//! Headless `core.affiliation.*` operations: thin adapters over the owner's
//! transaction API. Reads list and read affiliations under the actor's field
//! restrictions; every write is a reviewed safe write whose preview shares the
//! owner's checks without locking or writing and whose commit runs inside the
//! plan's audited transaction (E2 owns review, replay and the outer commit).
use crate::{
    contributions::*, identity, model::Affiliation, AffiliationId, AffiliationInput, CalendarDate,
    ContactFacts, EffectiveDates, OrganisationId, PersonId, Search, Update,
};
use bilibi_agent_api::{
    json::{Data, Output, Page},
    Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_person::{PersonInput, PersonKind, WriteError};
use bilibi_tenancy::{PartyProofs, Scope};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, OnceLock},
};

struct Bound {
    proofs: Arc<PartyProofs>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();
pub fn bind(
    proofs: Arc<PartyProofs>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
) -> bilibi_module_registry::Result<()> {
    BOUND.set(Bound { proofs, bulk }).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate affiliation agent binding".into())
    })
}
fn bound() -> bilibi_agent_api::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal.into())
}
fn not_found(error: Error) -> bilibi_agent_api::Error {
    match error {
        Error::NotFound => bilibi_agent_api::Error::NotFound,
        error if error.is_conflict() => {
            bilibi_agent_api::invalid("version", "is not the current version")
        }
        other => other.into(),
    }
}
fn positive(input: &Value, field: &str) -> bilibi_agent_api::Result<i64> {
    input[field]
        .as_i64()
        .filter(|value| *value > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive integer"))
}
fn id(input: &Value) -> bilibi_agent_api::Result<AffiliationId> {
    AffiliationId::new(positive(input, "affiliation_id")?)
        .map_err(|_| bilibi_agent_api::invalid("affiliation_id", "must be a positive integer"))
}
fn date(input: &Value, field: &str) -> bilibi_agent_api::Result<Option<CalendarDate>> {
    match &input[field] {
        Value::Null => Ok(None),
        Value::String(text) if text.trim().is_empty() => Ok(None),
        Value::String(text) => CalendarDate::try_from(text.trim().to_owned())
            .map(Some)
            .map_err(|_| bilibi_agent_api::invalid(field, "must be a YYYY-MM-DD calendar date")),
        _ => Err(bilibi_agent_api::invalid(
            field,
            "must be a YYYY-MM-DD calendar date",
        )),
    }
}
fn dates(input: &Value) -> bilibi_agent_api::Result<EffectiveDates> {
    EffectiveDates::new(date(input, "effective_from")?, date(input, "effective_to")?).map_err(
        |_| bilibi_agent_api::invalid("effective_to", "must be on or after effective_from"),
    )
}
/// The company an affiliation is with. `company_id` is the one name;
/// `organisation_id` is its old name and still works.
fn given_company(input: &Value) -> Option<(&'static str, &Value)> {
    input
        .get("company_id")
        .map(|value| ("company_id", value))
        .or_else(|| {
            input
                .get("organisation_id")
                .map(|value| ("organisation_id", value))
        })
}
fn organisation(input: &Value) -> bilibi_agent_api::Result<OrganisationId> {
    let (field, value) = given_company(input).ok_or_else(|| {
        bilibi_agent_api::invalid(
            "company_id",
            "is required: give company_id (organisation_id is its old name) or a company name",
        )
    })?;
    let id = value
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid(field, "must be a positive integer"))?;
    OrganisationId::new(id)
        .map_err(|_| bilibi_agent_api::invalid(field, "must be a positive integer"))
}
/// A namecard: a new human Person (name only; personal contacts stay with
/// `core.person.*`) and the work facts of their affiliation.
fn contact_input(input: &Value) -> bilibi_agent_api::Result<(PersonInput, ContactFacts)> {
    let name = input["name"]
        .as_str()
        .ok_or_else(|| bilibi_agent_api::invalid("name", "must be a string"))?;
    Ok((
        PersonInput {
            name: name.to_owned(),
            kind: PersonKind::Human,
            email: None,
            phone: None,
        },
        ContactFacts {
            organisation_id: organisation(input)?,
            title: bilibi_agent_api::optional_text_field(input, "title"),
            work_email: bilibi_agent_api::optional_text_field(input, "work_email"),
            work_phone: bilibi_agent_api::optional_text_field(input, "work_phone"),
            dates: dates(input)?,
        },
    ))
}
/// The Person owner's refusals, with its field names.
fn person_error(error: WriteError) -> bilibi_agent_api::Error {
    match error {
        WriteError::Validation(errors) => {
            let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for error in errors {
                fields
                    .entry(error.field.into())
                    .or_default()
                    .push(error.message.into());
            }
            bilibi_agent_api::Error::InvalidInput(fields)
        }
        // Affiliation's person writes send no custom values; a refusal of
        // one is reported on its field all the same.
        WriteError::CustomFields(errors) => {
            let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for error in errors {
                fields.entry(error.field).or_default().push(error.message);
            }
            bilibi_agent_api::Error::InvalidInput(fields)
        }
        WriteError::Backend(error) => not_found(error),
        WriteError::Retired | WriteError::SystemIdentity => Error::Forbidden.into(),
    }
}
fn create_input(input: &Value) -> bilibi_agent_api::Result<AffiliationInput> {
    Ok(AffiliationInput {
        person_id: PersonId::new(positive(input, "person_id")?)
            .map_err(|_| bilibi_agent_api::invalid("person_id", "must be a positive integer"))?,
        organisation_id: organisation(input)?,
        title: bilibi_agent_api::optional_text_field(input, "title"),
        work_email: bilibi_agent_api::optional_text_field(input, "work_email"),
        work_phone: bilibi_agent_api::optional_text_field(input, "work_phone"),
        dates: dates(input)?,
    })
}
/// The one company a name or registration number means, checked for a new
/// affiliation, or the words a row is refused with.
pub(crate) async fn named_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    text: &str,
) -> bilibi_database::Result<std::result::Result<OrganisationId, String>> {
    let text = text.trim();
    let found = bilibi_company::find_exact(client, scope, text, text).await?;
    let id = match found.as_slice() {
        [company] => OrganisationId::new(company.id).map_err(|_| Error::Internal)?,
        [] => return Ok(Err(format!("no company matches \"{text}\""))),
        _ => return Ok(Err(format!("\"{text}\" matches more than one company"))),
    };
    identity::preview_contact(
        client,
        scope,
        &ContactFacts {
            organisation_id: id,
            title: None,
            work_email: None,
            work_phone: None,
            dates: EffectiveDates::new(None, None).map_err(|_| Error::Internal)?,
        },
    )
    .await?;
    Ok(Ok(id))
}
/// A create input with its `company` name resolved into `company_id`.
async fn with_company(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    input: &Value,
) -> bilibi_agent_api::Result<Value> {
    let mut input = input.clone();
    let company = bilibi_agent_api::optional_text_field(&input, "company")
        .filter(|company| !company.trim().is_empty());
    let given = given_company(&input).is_some();
    match company {
        Some(_) if given => Err(bilibi_agent_api::invalid(
            "company",
            "give a company name or a company id, not both",
        )),
        Some(company) => {
            let id = named_company(client, scope, &company)
                .await?
                .map_err(|why| bilibi_agent_api::invalid("company", &why))?;
            input["company_id"] = json!(id.get());
            Ok(input)
        }
        None if given => Ok(input),
        None => Err(bilibi_agent_api::invalid(
            "company_id",
            "is required: give company_id (organisation_id is its old name) or a company name",
        )),
    }
}
/// The replacement facts of an update keep the record's immutable endpoints.
fn update_input(before: &Affiliation, input: &Value) -> bilibi_agent_api::Result<Update> {
    Ok(Update {
        version: positive(input, "version")?,
        affiliation: AffiliationInput {
            person_id: before.affiliation.person_id,
            organisation_id: before.affiliation.organisation_id,
            title: bilibi_agent_api::optional_text_field(input, "title"),
            work_email: bilibi_agent_api::optional_text_field(input, "work_email"),
            work_phone: bilibi_agent_api::optional_text_field(input, "work_phone"),
            dates: dates(input)?,
        },
    })
}
fn shape(error: Error) -> bilibi_agent_api::Error {
    match error {
        Error::Invalid => bilibi_agent_api::invalid(
            "affiliation",
            "title, work contacts or dates are not in the accepted shape",
        ),
        other => not_found(other),
    }
}
fn record(affiliation: Affiliation) -> Data {
    let masked: HashSet<_> = affiliation.restricted.iter().cloned().collect();
    Data::restricted(affiliation.json(), &masked)
}

enum Read {
    List,
    Get,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        "core/affiliation"
    }
    fn call<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let client = _client.sql_client().await?;
            match self {
                Self::List => {
                    let query: Search = serde_json::from_value(input.clone()).map_err(|_| {
                        bilibi_agent_api::invalid("query", "has an unknown or malformed field")
                    })?;
                    let page = identity::search(client, scope, &query)
                        .await
                        .map_err(shape)?;
                    Ok(Output::Page(Page {
                        entries: Data::Array(page.entries.into_iter().map(record).collect()),
                        page: page.page as u64,
                        page_size: page.page_size as u64,
                        total: page.total as u64,
                    }))
                }
                Self::Get => Ok(Output::Data(record(
                    identity::read(client, scope, id(input)?)
                        .await
                        .map_err(not_found)?,
                ))),
            }
        })
    }
}

enum Write {
    Create,
    Contact,
    Update,
    End,
    Unlink,
    ImportUndo,
}
impl Write {
    async fn preview_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        plan: &dyn OperationClient,
        scope: &Scope,
        input: &Value,
    ) -> bilibi_agent_api::Result<bilibi_agent_api::json::Output> {
        let bound = bound()?;
        let value = match self {
            Self::Create => {
                let input = create_input(&with_company(client, scope, input).await?)?;
                let input = identity::preview_create(client, scope, &bound.proofs, &input)
                    .await
                    .map_err(shape)?;
                bilibi_company::preview_writable_company(
                    plan,
                    input.organisation_id.get(),
                    "organisation_id",
                )?;
                json!({"summary":format!("Affiliate person {} with organisation {}; no account, employment or grant follows", input.person_id, input.organisation_id),"affiliation":input})
            }
            Self::Contact => {
                let (person, facts) = contact_input(input)?;
                let person = bilibi_person::preview_person(client, scope, &person)
                    .await
                    .map_err(person_error)?;
                let facts = identity::preview_contact(client, scope, &facts)
                    .await
                    .map_err(shape)?;
                bilibi_company::preview_writable_company(
                    plan,
                    facts.organisation_id.get(),
                    "organisation_id",
                )?;
                json!({"summary":format!("Create contact {} affiliated with organisation {}; no account, employment or grant follows", person.identity.name, facts.organisation_id),"person":person,"affiliation":facts})
            }
            Self::Update => {
                let before = identity::preview_write(
                    client,
                    scope,
                    id(input)?,
                    positive(input, "version")?,
                    UPDATE,
                )
                .await
                .map_err(not_found)?;
                let update = update_input(&before, input)?;
                bilibi_company::preview_writable_company(
                    plan,
                    before.affiliation.organisation_id.get(),
                    "organisation_id",
                )?;
                json!({"summary":"Replace an affiliation's title, visible work contacts and dates","before":record(before).encode(),"affiliation":update.affiliation,"version":update.version})
            }
            Self::End => {
                let before = identity::preview_write(
                    client,
                    scope,
                    id(input)?,
                    positive(input, "version")?,
                    UPDATE,
                )
                .await
                .map_err(not_found)?;
                let to = date(input, "effective_to")?
                    .ok_or_else(|| bilibi_agent_api::invalid("effective_to", "is required"))?;
                bilibi_company::preview_writable_company(
                    plan,
                    before.affiliation.organisation_id.get(),
                    "organisation_id",
                )?;
                json!({"summary":format!("End an affiliation on {}; identity, contacts and history are kept", to.as_str()),"before":record(before).encode(),"effective_to":to})
            }
            Self::Unlink => {
                let before = identity::preview_write(
                    client,
                    scope,
                    id(input)?,
                    positive(input, "version")?,
                    UNLINK,
                )
                .await
                .map_err(not_found)?;
                bilibi_company::preview_writable_company(
                    plan,
                    before.affiliation.organisation_id.get(),
                    "organisation_id",
                )?;
                json!({"summary":"Unlink an affiliation; the dated record is retained and refuses further edits","before":record(before).encode()})
            }
            Self::ImportUndo => {
                let (run, affiliation, version) = (
                    positive(input, "run_id")?,
                    id(input)?,
                    positive(input, "version")?,
                );
                bound
                    .bulk
                    .preview_undo(
                        client,
                        scope,
                        "core/affiliation.affiliations",
                        run,
                        &affiliation.get().to_string(),
                        version,
                    )
                    .await?;
                let before = identity::preview_write(client, scope, affiliation, version, IMPORT)
                    .await
                    .map_err(not_found)?;
                bilibi_company::preview_writable_company(
                    plan,
                    before.affiliation.organisation_id.get(),
                    "organisation_id",
                )?;
                json!({"summary":"Remove the unchanged affiliation created by this import","before":record(before).encode()})
            }
        };
        Ok(value.into())
    }
}
impl WriteHandler for Write {
    fn record_name(&self) -> Option<&'static str> {
        match self {
            Self::Create => Some("Affiliation"),
            Self::Contact => Some("Company contact"),
            _ => None,
        }
    }
    /// People's Contacts import is the one contact import a person picks.
    fn in_import_picker(&self) -> bool {
        !matches!(self, Self::Contact)
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        match self {
            Self::Create => Some(bilibi_agent_api::CreatedRecord {
                kind: "affiliation",
                id_pointer: "/id",
            }),
            Self::Contact => Some(bilibi_agent_api::CreatedRecord {
                kind: "person",
                id_pointer: "/person/id",
            }),
            _ => None,
        }
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(match self {
            Self::Contact => bilibi_agent_api::ResultPage::record("/contacts/{id}", "/person/id"),
            Self::Create | Self::Update | Self::End | Self::Unlink => {
                bilibi_agent_api::ResultPage::record_either(
                    "/contacts/{id}",
                    "/person_id",
                    "/person_id",
                )
            }
            Self::ImportUndo => {
                bilibi_agent_api::ResultPage::record_input("/imports/{id}", "/run_id")
            }
        })
    }
    fn accepts_references(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Create => &[
                ("company_id", "company"),
                ("organisation_id", "company"),
                ("person_id", "person"),
            ],
            Self::Contact => &[("company_id", "company"), ("organisation_id", "company")],
            _ => &[],
        }
    }
    fn preview_dependent<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
        references: &'a bilibi_agent_api::PlanReferences,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            references.require(self.accepts_references())?;
            let plan = client;
            let client = plan.transaction().ok_or(Error::Internal)?;
            let resolved;
            let company_referenced =
                references.contains("company_id") || references.contains("organisation_id");
            let input = if matches!(self, Self::Create) && !company_referenced {
                resolved = with_company(client, scope, input).await?;
                &resolved
            } else {
                input
            };
            let (title, email, phone) = crate::model::normalize_work(
                &bilibi_agent_api::optional_text_field(input, "title"),
                &bilibi_agent_api::optional_text_field(input, "work_email"),
                &bilibi_agent_api::optional_text_field(input, "work_phone"),
                None,
            )
            .map_err(shape)?;
            let dates = dates(input)?;
            identity::preview_work(client, scope, email.is_some(), phone.is_some()).await?;
            if !company_referenced {
                identity::preview_contact(
                    client,
                    scope,
                    &ContactFacts {
                        organisation_id: organisation(input)?,
                        title: title.clone(),
                        work_email: email.clone(),
                        work_phone: phone.clone(),
                        dates: dates.clone(),
                    },
                )
                .await
                .map_err(shape)?;
                let field = given_company(input)
                    .map(|(field, _)| field)
                    .unwrap_or("company_id");
                bilibi_company::preview_writable_company(plan, organisation(input)?.get(), field)?;
            } else {
                // A newly created company cannot be the actor's existing company.
                bilibi_authz::authorize_key(client, scope, "admin.company.tenant-wide.manage")
                    .await?;
            }
            let person = if matches!(self, Self::Contact) {
                Some(
                    bilibi_person::preview_person(
                        client,
                        scope,
                        &PersonInput {
                            name: bilibi_agent_api::text_field(input, "name"),
                            kind: PersonKind::Human,
                            email: None,
                            phone: None,
                        },
                    )
                    .await
                    .map_err(person_error)?,
                )
            } else {
                if !references.contains("person_id") {
                    bound()?
                        .proofs
                        .person(
                            client,
                            scope,
                            PersonId::new(positive(input, "person_id")?)
                                .map_err(|_| Error::Invalid)?,
                        )
                        .await?;
                }
                None
            };
            Ok(json!({"summary":"Create a contact affiliation; no account, employment or grant follows", "person":person, "person_id":input.get("person_id"),"company_id":given_company(input).map(|(_, value)| value).cloned().unwrap_or(Value::Null),"title":title,"work_email":email,"work_phone":phone,"dates":dates}).into())
        })
    }
    fn owner(&self) -> &'static str {
        "core/affiliation"
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            // The door's own transaction when it gives one, else its unit's
            // connection (ADR 38).
            match client.transaction() {
                Some(tx) => self.preview_on(tx, client, scope, input).await,
                None => {
                    let pooled = client.sql_client().await?;
                    self.preview_on(pooled, client, scope, input).await
                }
            }
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let affiliation = match self {
                Self::Create => {
                    let input = with_company(tx.sql(), scope, input).await?;
                    identity::create(tx, scope, &create_input(&input)?).await
                }
                Self::Contact => {
                    let (person, facts) = contact_input(input)?;
                    let person = bilibi_person::create_person(tx, scope, &person)
                        .await
                        .map_err(person_error)?;
                    let affiliation = identity::create(tx, scope, &facts.for_person(person.id))
                        .await
                        .map_err(shape)?;
                    let masked: HashSet<_> = person.restricted.iter().cloned().collect();
                    let mut data = BTreeMap::new();
                    data.insert("person".into(), Data::restricted(person.json(), &masked));
                    data.insert("affiliation".into(), record(affiliation));
                    data.insert(
                        "path".into(),
                        Data::from(json!(format!("/contacts/{}", person.id.get()))),
                    );
                    return Ok(Output::Data(Data::Object(data)));
                }
                Self::Update => {
                    let id = id(input)?;
                    let version = positive(input, "version")?;
                    let before = identity::preview_write(tx.sql(), scope, id, version, UPDATE)
                        .await
                        .map_err(not_found)?;
                    identity::update(tx, scope, id, &update_input(&before, input)?).await
                }
                Self::End => {
                    let to = date(input, "effective_to")?
                        .ok_or_else(|| bilibi_agent_api::invalid("effective_to", "is required"))?;
                    identity::end(tx, scope, id(input)?, positive(input, "version")?, to).await
                }
                Self::Unlink => {
                    identity::unlink(tx, scope, id(input)?, positive(input, "version")?).await
                }
                Self::ImportUndo => {
                    let (run, affiliation, version) = (
                        positive(input, "run_id")?,
                        id(input)?,
                        positive(input, "version")?,
                    );
                    bound()?
                        .bulk
                        .claim_undo(
                            tx,
                            scope,
                            "core/affiliation.affiliations",
                            run,
                            &affiliation.get().to_string(),
                            version,
                        )
                        .await?;
                    identity::undo_import(tx, scope, affiliation, version).await?;
                    return Ok(json!({"affiliation_id":affiliation.get(),"removed":true}).into());
                }
            }
            .map_err(shape)?;
            Ok(Output::Data(record(affiliation)))
        })
    }
}

fn id_schema() -> Value {
    json!({"type":"integer","minimum":1})
}
fn date_schema() -> Value {
    json!({"type":"string","format":"date"})
}
fn facts() -> serde_json::Map<String, Value> {
    json!({
        "title":crate::web::fields::TITLE.input(json!({"maxLength":160})),
        "work_email":crate::web::fields::WORK_EMAIL.input(json!({"maxLength":254})),
        "work_phone":crate::web::fields::WORK_PHONE.input(json!({"maxLength":64})),
        "effective_from":crate::web::fields::EFFECTIVE_FROM.input(json!({})),
        "effective_to":crate::web::fields::EFFECTIVE_TO.input(json!({}))
    })
    .as_object()
    .cloned()
    .expect("object")
}
fn company_id_schema() -> Value {
    json!({"type":"integer","minimum":1,"title":"Company ID","description":"The company's id. Required where no company name is given.","x-bilibi-reference":"company"})
}
fn legacy_company_id_schema() -> Value {
    json!({"type":"integer","minimum":1,"title":"Company ID (old name)","description":"Old name for company_id; still accepted."})
}
fn list_schema() -> Value {
    json!({"type":"object","properties":{
        "person_id":id_schema(),"company_id":company_id_schema(),"organisation_id":legacy_company_id_schema(),
        "include_unlinked":{"type":"boolean"},"on":date_schema(),
        "page":{"type":"integer","minimum":1,"maximum":1000000},"page_size":{"type":"integer","minimum":1,"maximum":100}
    }})
}
fn get_schema() -> Value {
    json!({"type":"object","required":["affiliation_id"],"properties":{"affiliation_id":id_schema()}})
}
fn create_schema() -> Value {
    let mut properties = facts();
    properties.insert("person_id".into(), id_schema());
    properties.insert("company_id".into(), company_id_schema());
    properties.insert("organisation_id".into(), legacy_company_id_schema());
    properties.insert(
        "company".into(),
        json!({"type":"string","maxLength":255,"title":"Company","description":"The company's name or registration number, instead of company_id.","x-bilibi-headers":["company name","employer"]}),
    );
    json!({"type":"object","required":["person_id"],"properties":properties})
}
fn contact_schema() -> Value {
    let mut properties = facts();
    properties.insert("name".into(), json!({"type":"string","maxLength":160}));
    properties.insert("company_id".into(), company_id_schema());
    properties.insert(
        "organisation_id".into(),
        crate::web::fields::ORGANISATION_ID
            .input(json!({"minimum":1, "description":"Old name for company_id; still accepted."})),
    );
    json!({"type":"object","required":["name"],"properties":properties})
}
fn contact_output() -> Value {
    json!({"type":"object","description":"The new person (identity only), their affiliation and the person's page path. No account, employment or grant."})
}
fn update_schema() -> Value {
    let mut properties = facts();
    properties.insert("affiliation_id".into(), id_schema());
    properties.insert("version".into(), id_schema());
    json!({"type":"object","required":["affiliation_id","version"],"properties":properties})
}
fn end_schema() -> Value {
    json!({"type":"object","required":["affiliation_id","version","effective_to"],"properties":{"affiliation_id":id_schema(),"version":id_schema(),"effective_to":crate::web::fields::EFFECTIVE_TO.input(json!({}))}})
}
fn unlink_schema() -> Value {
    json!({"type":"object","required":["affiliation_id","version"],"properties":{"affiliation_id":id_schema(),"version":id_schema()}})
}
fn import_undo_schema() -> Value {
    json!({"type":"object","required":["run_id","affiliation_id","version"],"properties":{"run_id":bilibi_bulk_data::import_run_id_schema(),"affiliation_id":id_schema(),"version":id_schema()}})
}
fn one_output() -> Value {
    json!({"type":"object","description":"One affiliation: person_id, organisation_id, title, work contacts, inclusive effective_from/effective_to, unlinked_at and version. A hidden work contact reads as {\"restricted\":true}."})
}
fn import_undo_output() -> Value {
    json!({"type":"object","description":"The removed affiliation id and removed=true."})
}
fn many_output() -> Value {
    json!({"type":"array","description":"Bounded affiliations with work contacts redacted under your current role restrictions."})
}
inventory::submit! { Contribution::new(DEFINITIONS, "core/affiliation.agent", Provenance { module: "core/affiliation", source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key:"core.affiliation.list", title:"List affiliations", summary:"List a person's or an organisation's dated work affiliations, optionally on one calendar day.", keywords:&["affiliation","contact","organisation","person","work"], capability:LIST, input:list_schema, output:many_output, handler:Handler::Read(&Read::List),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.get", title:"Read an affiliation", summary:"Read one affiliation with its visible work contacts and dates.", keywords:&["affiliation","work","contact"], capability:VIEW, input:get_schema, output:one_output, handler:Handler::Read(&Read::Get),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.create", title:"Affiliate a person with an organisation", summary:"Record a dated position with optional title and work contacts. Creates no account, employment or grant.", keywords:&["affiliation","add","position","work","contact"], capability:CREATE, input:create_schema, output:one_output, handler:Handler::SafeWrite(&Write::Create),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.contact.create", title:"Create a contact from a namecard", summary:"Create a new person and their dated affiliation with an organisation in one reviewed write: name, title and work contacts. Creates no account, employment or grant.", keywords:&["namecard","contact","vendor","customer","person","affiliation","add", "save a business card or name card", "new contact at a customer or supplier"], capability:CREATE, input:contact_schema, output:contact_output, handler:Handler::SafeWrite(&Write::Contact),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.update", title:"Update an affiliation", summary:"Replace the title, visible work contacts and dates using the current version; person and organisation never change.", keywords:&["affiliation","edit","title","dates"], capability:UPDATE, input:update_schema, output:one_output, handler:Handler::SafeWrite(&Write::Update),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.end", title:"End an affiliation", summary:"Set the inclusive end date; identity, contacts and history are kept.", keywords:&["affiliation","end","leave"], capability:UPDATE, input:end_schema, output:one_output, handler:Handler::SafeWrite(&Write::End),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.unlink", title:"Unlink an affiliation", summary:"Retain the dated record while refusing further edits and binding proofs. Never deletes.", keywords:&["affiliation","unlink","remove"], capability:UNLINK, input:unlink_schema, output:one_output, handler:Handler::SafeWrite(&Write::Unlink),channels:Channels::Every,step_up:&[] },
        Operation { key:"core.affiliation.import.undo", title:"Remove an imported affiliation", summary:"Remove an unchanged affiliation created by an import that is currently being undone. Referenced affiliations are left in place.", keywords:&["affiliation","import","undo"], capability:IMPORT, input:import_undo_schema, output:import_undo_output, handler:Handler::SafeWrite(&Write::ImportUndo),channels:Channels::Every,step_up:&[] },
    ],
    guides: &[
        Guide { key:"core.affiliation", title:"Work affiliations", summary:"Dated person-to-organisation positions with work contacts, independent of accounts and People employment.", keywords:&["affiliation","work","contact","organisation","person","employment"], capability:LIST,
            body:"Postal addresses are saved and linked through core.address, not a scalar field here. Search address or read guide core.address. Use core.address.company.list or core.address.person.list to find existing addresses; create_and_attach or attach links an office, billing or other address to its company or contact. Use one ordered plan for new companies, contacts, affiliations and addresses, with {\"$ref\":\"1.id\"} for the record created by step 1; review_entries accepts operations for linked steps.\n\nAn affiliation links one Person to one company (company_id, or company with its exact name or registration number; organisation_id is the old name and still works) for a dated position: optional title, work email and work phone, and inclusive effective_from/effective_to calendar dates (YYYY-MM-DD); a missing bound is open. A person may hold several affiliations at once, including several positions at one organisation. Work contacts never replace personal contacts (core.person.*), and no affiliation creates a login, grant or employment: People owns Employment and points at an affiliation with our own company.\n\nFor a namecard (vendor or customer contact), search core.company.list, core.person.list and core.person.duplicates first; create or reuse the company and assign its role with core.company.relationship.assign. A new person and their position are one write, core.affiliation.contact.create (name, organisation_id, optional title, work_email, work_phone and dates); an existing person gets core.affiliation.create. List with core.affiliation.list by person_id or company_id; add on=YYYY-MM-DD to keep only affiliations in effect that day, and include_unlinked=true to see retained unlinked records. Create, update, end and unlink go through a dry run and explicit review before the write. Update sends affiliation_id, the current version and the replacement title, work_email, work_phone, effective_from and effective_to; an omitted or empty visible contact clears it, and a hidden contact (read as restricted) must be omitted and is preserved. The person and organisation of an affiliation never change: create another affiliation to move someone. End sets effective_to; unlink keeps the record read-only. Archived companies and retired or protected system persons refuse new or changed affiliations." },
        Guide { key:"core.affiliation.contact", title:"Link a contact person to a company", summary:"Find or create a company and contact person, then link them with core.affiliation.contact.create or core.affiliation.create; grants no login or access.", keywords:&["contact","link","person","company","affiliation","namecard","add","employer","customer","vendor"], capability:CREATE,
            body:"To link a contact person to a company:\n\n1. Find the company first with core.company.list (use primary: true for your own primary company, or search by name/code) or core.company.duplicates. Reuse an existing company; if it does not exist yet, create it with core.company.create as step 1 of an ordered plan and refer to it as {\"$ref\":\"1.id\"} in company_id.\n2. Check whether the person already exists with core.person.list or core.person.duplicates.\n3. Choose the write:\n   - New person + affiliation in one step: core.affiliation.contact.create (name, company_id, and optional title, work_email, work_phone, effective_from, effective_to).\n   - Existing person: reuse their person_id with core.affiliation.create (person_id, company_id or exact company name, and optional title, work_email, work_phone, dates).\n4. Review the dry run (plan or review_entries) and commit after approval.\n\nAn affiliation records a work contact only. It grants no login, workspace access, role or HR employment." },
    ],
}) }
