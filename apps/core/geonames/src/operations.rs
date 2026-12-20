//! Reviewed corrections for the GeoNames index pages and AI Connect.
use crate::{
    corrections::{DivisionReview, EXPECTED_ADMIN1_NAME},
    names::{self, Rename},
    Admin1Index, CountryIndex, Geonames, IndexQuery, NameWriteError, PostcodeDraft,
    PostcodeWriteError, LIST, UPDATE,
};
use bilibi_agent_api::{
    json::{Data, Output, Page},
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance, RegistryError};
use bilibi_tenancy::Scope;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};

pub(crate) const COUNTRY: &str = "core.geonames.country.rename";
pub(crate) const ADMIN1: &str = "core.geonames.admin1.rename";
pub(crate) const POSTCODE_NEW: &str = "core.geonames.postcode.create";
pub(crate) const POSTCODE_EDIT: &str = "core.geonames.postcode.update";
const OWNER: &str = "core/geonames";

static GEONAMES: OnceLock<Arc<Geonames>> = OnceLock::new();

pub(crate) fn bind(geonames: Arc<Geonames>) -> bilibi_module_registry::Result<()> {
    GEONAMES
        .set(geonames)
        .map_err(|_| RegistryError::Service("duplicate GeoNames binding".into()))
}

fn geonames() -> Result<&'static Geonames, AgentError> {
    GEONAMES
        .get()
        .map(Arc::as_ref)
        .ok_or(Error::Internal.into())
}

fn value(row: impl Serialize) -> Result<Value, AgentError> {
    serde_json::to_value(row).map_err(|_| Error::Internal.into())
}

impl From<NameWriteError> for AgentError {
    fn from(error: NameWriteError) -> Self {
        match error {
            NameWriteError::NotFound => Self::NotFound,
            NameWriteError::Blank
            | NameWriteError::Multiline
            | NameWriteError::Nul
            | NameWriteError::TooLong(_)
            | NameWriteError::Unchanged => bilibi_agent_api::invalid("name", error.to_string()),
            NameWriteError::Access(error) => error.into(),
        }
    }
}

impl From<PostcodeWriteError> for AgentError {
    fn from(error: PostcodeWriteError) -> Self {
        match error {
            PostcodeWriteError::NotFound => Self::NotFound,
            PostcodeWriteError::Stale => Error::Conflict.into(),
            PostcodeWriteError::Invalid(errors) => bilibi_agent_api::invalid_fields(errors),
            PostcodeWriteError::Access(error) => error.into(),
        }
    }
}

struct Index;

impl ReadHandler for Index {
    fn owner(&self) -> &'static str {
        OWNER
    }

    fn on_unit(&self) -> bool {
        true
    }

    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        _: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let query = IndexQuery {
                page: input["page"].as_u64(),
                page_size: input["page_size"].as_u64(),
                search: input["search"].as_str().map(str::to_owned),
                country_iso: input["country_iso"].as_str().map(str::to_owned),
                ..IndexQuery::default()
            };
            let geonames = geonames()?;
            match input["dataset"].as_str() {
                Some("countries") => listed(geonames.page_countries(db, &query).await),
                Some("admin1") => listed(geonames.page_admin1(db, &query).await),
                Some("postcodes") => listed(geonames.page_postcodes(db, &query).await),
                _ => Err(bilibi_agent_api::invalid(
                    "dataset",
                    "Choose countries, admin1 or postcodes",
                )),
            }
        })
    }
}

fn listed<T: Serialize>(page: Result<crate::Page<T>, Error>) -> Result<Output, AgentError> {
    let page = page.map_err(|error| match error {
        Error::Refused(message) if message == crate::query::INVALID_SEARCH => {
            bilibi_agent_api::invalid("search", message)
        }
        other => other.into(),
    })?;
    let entries = page
        .entries
        .into_iter()
        .map(|row| value(row).map(Data::from))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Output::Page(Page {
        entries: Data::Array(entries),
        page: page.page,
        page_size: page.page_size,
        total: page.total_entries,
    }))
}

impl WriteHandler for Rename {
    fn owner(&self) -> &'static str {
        OWNER
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(match self {
            Self::Country => crate::COUNTRIES_PATH,
            Self::Admin1 => crate::ADMIN1_PATH,
        }))
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_key(sql, scope, LIST).await?;
            let id = id(input)?;
            let (code, before) = self
                .current(sql, scope, id)
                .await?
                .ok_or(AgentError::NotFound)?;
            if before != required(input, "expected_name")? {
                return Err(Error::Conflict.into());
            }
            let name = names::validated(required(input, "name")?, Some(&before))?;
            let target = match self {
                Self::Country => format!("Country {code}"),
                Self::Admin1 => format!("Division {code}"),
            };
            Ok(json!({
                "id": id,
                "target": target,
                "changes": [{"field": "name", "from": before, "to": name}],
            })
            .into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(tx.sql(), scope, LIST).await?;
            let row = self
                .write(
                    tx.sql(),
                    scope,
                    id(input)?,
                    Some(required(input, "expected_name")?),
                    required(input, "name")?,
                )
                .await?;
            let receipt = match self {
                Self::Country => value(CountryIndex::from_row(&row))?,
                Self::Admin1 => value(Admin1Index::from_row(&row))?,
            };
            Ok(receipt.into())
        })
    }
}

enum PostcodeWrite {
    Create,
    Edit,
}

impl PostcodeWrite {
    fn target<'a>(&self, input: &'a Value) -> Result<Option<(i64, &'a str)>, AgentError> {
        match self {
            Self::Create => Ok(None),
            Self::Edit => Ok(Some((id(input)?, required(input, "revision")?))),
        }
    }

    fn draft(&self, input: &Value) -> PostcodeDraft {
        let params = PostcodeDraft::FIELDS
            .into_iter()
            .filter_map(|field| Some((field.to_owned(), input[field].as_str()?.to_owned())))
            .collect();
        let mut draft = PostcodeDraft::from_params(&params);
        if matches!(self, Self::Create) {
            draft
                .accuracy
                .get_or_insert_with(|| crate::corrections::DEFAULT_ACCURACY.to_string());
        }
        draft
    }
}

impl WriteHandler for PostcodeWrite {
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Create).then_some(bilibi_agent_api::CreatedRecord {
            kind: "postcode",
            id_pointer: "/id",
        })
    }
    fn owner(&self) -> &'static str {
        OWNER
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(crate::POSTCODES_PATH))
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let sql = client.sql_client().await?;
            bilibi_authz::authorize_key(sql, scope, LIST).await?;
            let preview = geonames()?
                .preview_postcode(
                    sql,
                    scope,
                    self.target(input)?,
                    &self.draft(input),
                    input[EXPECTED_ADMIN1_NAME].as_str(),
                )
                .await?;
            Ok(preview.into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            bilibi_authz::authorize_key(tx.sql(), scope, LIST).await?;
            let geonames = geonames()?;
            let draft = self.draft(input);
            let division = DivisionReview::Expected(input[EXPECTED_ADMIN1_NAME].as_str());
            let row = match self.target(input)? {
                Some((id, revision)) => {
                    geonames
                        .update_postcode_in(tx, scope, id, revision, &draft, division)
                        .await?
                }
                None => {
                    geonames
                        .create_postcode_in(tx, scope, &draft, division)
                        .await?
                }
            };
            Ok(value(row)?.into())
        })
    }
}

fn id(input: &Value) -> Result<i64, AgentError> {
    input["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or_else(|| bilibi_agent_api::invalid("id", "is required"))
}

fn required<'a>(input: &'a Value, field: &str) -> Result<&'a str, AgentError> {
    let value = input[field]
        .as_str()
        .ok_or_else(|| bilibi_agent_api::invalid(field, "is required"))?;
    if value.contains('\0') {
        return Err(bilibi_agent_api::invalid(
            field,
            "must not contain a NUL character",
        ));
    }
    Ok(value)
}

fn index_input() -> Value {
    json!({"type":"object","required":["dataset"],"additionalProperties":false,"properties":{
        "dataset":{"type":"string","enum":["countries","admin1","postcodes"]},
        "page":{"type":"integer","minimum":1},
        "page_size":{"type":"integer","enum":crate::query::PAGE_SIZES.into_iter().filter(|size| *size <= 100).collect::<Vec<_>>()},
        "search":{"type":"string","maxLength":crate::query::MAX_SEARCH},
        "country_iso":{"type":"string","maxLength":2,"description":"Restrict first-level divisions to this country code."}
    }})
}

fn rename_input() -> Value {
    json!({"type":"object","required":["id","expected_name","name"],"additionalProperties":false,"properties":{
        "id":{"type":"integer","minimum":1},
        "expected_name":{"type":"string","maxLength":4096,"description":"The current name from core.geonames.index."},
        "name":{"type":"string","maxLength":4096,"description":"The new name, up to 255 characters after trimming."}
    }})
}

fn postcode_input(required: &[&str], preserve_empty: &[&str]) -> Value {
    let mut schema =
        json!({"type":"object","required":required,"additionalProperties":false,"properties":{}});
    for field in PostcodeDraft::FIELDS {
        schema["properties"][field] = json!({"type":"string","maxLength":4096});
    }
    for &field in preserve_empty {
        schema["properties"][field]["x-bilibi-review-preserve-empty"] = true.into();
    }
    schema["properties"][EXPECTED_ADMIN1_NAME] = json!({
        "type": "string",
        "title": "Current division name",
        "maxLength": 255,
        "description": "When assigning a division, send its exact current name from the admin1 GeoNames index."
    });
    schema
}

fn create_input() -> Value {
    postcode_input(&["country_iso", "postcode", "place_name"], &["accuracy"])
}

fn edit_input() -> Value {
    let mut schema = postcode_input(
        &["id", "revision"],
        &["admin1_code", "latitude", "longitude", "accuracy"],
    );
    schema["properties"]["id"] = json!({"type":"integer","minimum":1});
    schema["properties"]["revision"] = json!({"type":"string","maxLength":128,"description":"The postcode revision from core.geonames.index."});
    schema
}

fn index_output() -> Value {
    json!({"type":"array","description":"The matching index rows with ids, current names and postcode revisions."})
}

fn write_output() -> Value {
    json!({"type":"object","description":"The review shows the changed values. A successful commit returns the updated row."})
}

inventory::submit! { Contribution::new(DEFINITIONS, OWNER, Provenance { module: OWNER, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "core.geonames.index", title: "GeoNames", summary: "Find countries, first-level divisions and postcodes. Read the id, name or postcode revision before proposing a correction.", keywords: &["geonames", "country", "state", "province", "postcode"], capability: LIST, input: index_input, output: index_output, handler: Handler::Read(&Index), channels: Channels::Every, step_up: &[] },
        Operation { key: COUNTRY, title: "Change a country name", summary: "Correct a country's name in the installation's GeoNames data.", keywords: &["geonames", "country", "rename"], capability: UPDATE, input: rename_input, output: write_output, handler: Handler::SafeWrite(&Rename::Country), channels: Channels::Every, step_up: &[] },
        Operation { key: ADMIN1, title: "Change a state or province name", summary: "Correct a first-level division's name in the installation's GeoNames data.", keywords: &["geonames", "admin1", "state", "province", "rename"], capability: UPDATE, input: rename_input, output: write_output, handler: Handler::SafeWrite(&Rename::Admin1), channels: Channels::Every, step_up: &[] },
        Operation { key: POSTCODE_NEW, title: "Add a postcode", summary: "Add a postcode to the installation's GeoNames data as an operator correction. Omitted accuracy defaults to 4. Send an empty string for unknown accuracy.", keywords: &["geonames", "postcode", "create"], capability: UPDATE, input: create_input, output: write_output, handler: Handler::SafeWrite(&PostcodeWrite::Create), channels: Channels::Every, step_up: &[] },
        Operation { key: POSTCODE_EDIT, title: "Correct a postcode", summary: "Change a postcode or its place name at the revision you read. Send only the fields to change. An empty string clears an optional field.", keywords: &["geonames", "postcode", "place", "name", "correct"], capability: UPDATE, input: edit_input, output: write_output, handler: Handler::SafeWrite(&PostcodeWrite::Edit), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[],
}) }
