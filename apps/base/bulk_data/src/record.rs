//! The optional contribution: one entry per record type a module
//! configures for import, export or bulk update, naming the contracts that do
//! the work. The fields a column can map to are data, not code: the top-level
//! scalar properties of the create contract's input schema; the fields a bulk
//! update may set are scalar properties of the update contract's fields that
//! the owner names. Boot refuses an unknown or foreign contract, a write a job
//! cannot call (one that declares step-up or leaves out the job door), an
//! undeclared or foreign capability, a match field, reference, parent or bulk
//! field that does not exist, and a list contract a job cannot page through.
use bilibi_agent_api::{job::JobContracts, RegisteredOperation};
use bilibi_module_registry::{Catalog, Consumer, Entry, RegistryError};
use bilibi_records::Records;
use serde_json::Value;
use std::collections::BTreeMap;

pub const RECORD_TYPES: &str = "base/bulk_data.record_types";

/// Keep the starter's selected desk in this tenant-wide type's jobs, for
/// contracts that use `Scope::current_company()`. Queue rechecks access.
/// Contribute under the owner's RecordType or discovered operation key.
/// This neither requires a desk nor changes who can see the records.
#[derive(Debug)]
pub struct KeepDesk;

pub const KEEP_DESK: &str = "base/bulk_data.keep_desk";
inventory::submit! { Consumer::new::<KeepDesk>(KEEP_DESK, "base/bulk_data", |_| Ok(())) }

/// A record type people may import, export or update in bulk, contributed with
/// `Contribution::new(RECORD_TYPES, "<module>.<name>", …)`; that id is the
/// type's key in runs and saved mappings, so keep it stable.
#[derive(Clone, Debug)]
pub struct RecordType {
    /// What the records are called, plural: "Contacts".
    pub label: &'static str,
    /// The owner's Grid table: a field restricted there for the person is
    /// not offered for mapping.
    pub table: &'static str,
    /// The record's page with `{id}`, for links from row results.
    pub path: Option<&'static str>,
    /// ID property in list records, create results and duplicate candidates.
    pub id: &'static str,
    /// Explicit import configuration. Discovery can find the create contract
    /// independently when this is `None`.
    pub import: Option<Import>,
    /// Taking a list's records out to CSV; `None` when the type offers none.
    pub export: Option<Export>,
    /// Changing one field on many records; `None` when the type offers none.
    pub bulk_update: Option<BulkUpdate>,
}

/// Setting one field on many records at once: the selected records, or every
/// record a list's filters match (resolved once, when the update starts),
/// each through the owner's update contract as the person, so a record
/// changed since then is refused by the owner's version fence.
#[derive(Clone, Debug)]
pub struct BulkUpdate {
    /// The owner's capability to update this type in bulk (verb
    /// `bulk-update`), from its own vocabulary; checked again for every
    /// record, beside the update contract's own.
    pub capability: &'static str,
    /// The owner's list read contract, open to the job door, taking integer
    /// `page` and `page_size` and answering records with their id under
    /// [`RecordType::id`] and their `version`.
    pub list: &'static str,
    /// The owner's read of one record by `get_id`, answering it with its
    /// `version`; hidden fields read as `{"restricted": true}`.
    pub get: &'static str,
    pub get_id: &'static str,
    /// The owner's update contract with its id, version and fields
    /// properties, as in [`Duplicates`]: the record's other fields keep the
    /// values it reads, and a hidden one is left out.
    pub update: &'static str,
    pub update_id: &'static str,
    pub update_version: &'static str,
    pub update_fields: &'static str,
    /// The fields people may set in bulk: choices, dates, flags, numbers or
    /// an owner's id, each a scalar property of the update's fields.
    pub fields: &'static [&'static str],
}

/// Taking a list's filtered records out to CSV, with the columns shown.
#[derive(Clone, Debug)]
pub struct Export {
    /// The owner's capability to export this type (verb `export`), from its
    /// own vocabulary; checked again when the export runs.
    pub capability: &'static str,
    /// The owner's list read contract, open to the job door: it takes the
    /// list's filters with integer `page` (from 1) and `page_size`, and
    /// answers one page of records (an array), each with its id under
    /// [`RecordType::id`].
    pub list: &'static str,
}

#[derive(Clone, Debug)]
pub struct Import {
    /// The owner's capability to import this type, from its own vocabulary;
    /// checked again for every row, beside each contract's own.
    pub capability: &'static str,
    /// The owner's write contract creating one record.
    pub create: &'static str,
    pub duplicates: Option<Duplicates>,
    pub references: &'static [Reference],
}

/// Matching a row to an existing record, and updating it.
#[derive(Clone, Debug)]
pub struct Duplicates {
    /// The owner's read contract answering candidate records (an array).
    pub read: &'static str,
    /// Create fields passed to it under the same names; a row with none of
    /// them matches nothing.
    pub fields: &'static [&'static str],
    /// The owner's update contract.
    pub update: &'static str,
    /// Its record id and version properties, filled from the candidate's
    /// id and `version`.
    pub update_id: &'static str,
    pub update_version: &'static str,
    /// The property holding the record's fields, or `""` when they sit
    /// beside the id and version. A field the file leaves out keeps the
    /// candidate's value.
    pub update_fields: &'static str,
}

/// The match values of one create input.
pub type RowKeys = fn(&serde_json::Map<String, Value>) -> Vec<String>;

/// Matching for a record type declared by its create contract alone,
/// contributed to [`IMPORT_MATCHING`] under that type's key by its owner.
#[derive(Debug)]
pub struct ImportMatching {
    pub duplicates: Duplicates,
    /// The values by which a create input matches another row of its file,
    /// equal exactly when `duplicates.read` would match the two records.
    pub keys: RowKeys,
}

/// Checks whether a matched candidate record (from `Duplicates::read`, or an
/// earlier row of the same file during a dry run) belongs to a different record
/// that shares a match key, returning a plain refusal message when the row
/// must be reported as an error rather than silently skipped or overwritten.
pub type DuplicateConflictCheck = fn(&serde_json::Map<String, Value>, &Value) -> Option<String>;

/// Compact candidate facts extracted from a create row during a dry run so
/// later rows of the same file can check for duplicate conflicts.
pub type RowCandidate = fn(&serde_json::Map<String, Value>) -> Value;

/// Optional conflict guard for a record type with duplicate matching,
/// contributed to [`IMPORT_DUPLICATE_CONFLICTS`] under that type's key by its
/// owner. When `keys` and `candidate` are supplied, a dry run also detects
/// collisions between rows of the same file before anything is written.
#[derive(Debug)]
pub struct ImportDuplicateConflict {
    pub check: DuplicateConflictCheck,
    pub keys: Option<RowKeys>,
    pub candidate: Option<RowCandidate>,
}

pub const IMPORT_DUPLICATE_CONFLICTS: &str = "base/bulk_data.import_duplicate_conflicts";
inventory::submit! { Consumer::new::<ImportDuplicateConflict>(IMPORT_DUPLICATE_CONFLICTS, "base/bulk_data", |_| Ok(())) }

pub const IMPORT_MATCHING: &str = "base/bulk_data.import_matching";
inventory::submit! { Consumer::new::<ImportMatching>(IMPORT_MATCHING, "base/bulk_data", |_| Ok(())) }

/// A create field holding another record's id.
#[derive(Debug)]
pub struct Reference {
    pub field: &'static str,
    /// A record type (its key) whose earlier import this field may name by
    /// that run's source key column: parent then child.
    pub parent: Option<&'static str>,
    /// A read contract finding the record by one value; it must answer
    /// exactly one record.
    pub lookup: Option<Lookup>,
}

#[derive(Debug)]
pub struct Lookup {
    pub read: &'static str,
    /// The read's input property the cell's value goes in.
    pub by: &'static str,
    /// What the looked-up records are called, singular: "company".
    pub noun: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Tenant-defined values retain their exact string representation.
    Custom(bilibi_custom_fields::Kind),
    Text,
    Date,
    Integer,
    Number,
    Boolean,
}
impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Custom(kind) => kind.as_str(),
            Self::Text => "text",
            Self::Date => "date",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::Boolean => "boolean",
        }
    }
}

/// The JSON value a structured CSV cell supplies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Structure {
    Object,
    Array,
}

/// A field a column (or a fixed value) can fill.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub label: String,
    pub kind: Kind,
    pub required: bool,
    pub choices: Vec<String>,
    /// Human-readable labels for known choices (e.g. from a pick list), keyed by code.
    pub choice_labels: BTreeMap<String, String>,
    pub reference: Option<&'static Reference>,
    pub structure: Option<Structure>,
    /// Property names withheld from this caller in a structured CSV value.
    pub blocked_properties: std::collections::BTreeSet<String>,
    /// Other header names this field answers to, declared by its owner.
    pub synonyms: Vec<String>,
    /// The value the owner gives when a row leaves it out.
    pub default: Option<Value>,
}

impl Field {
    pub fn input_type(&self) -> &'static str {
        match self.structure {
            Some(Structure::Object) => "object",
            Some(Structure::Array) => "array",
            None => self.kind.as_str(),
        }
    }

    /// Human-readable label for a choice value: its pick-list label when known,
    /// otherwise the code in sentence case (`"human"` -> `"Human"`).
    pub fn choice_label(&self, code: &str) -> String {
        self.choice_labels
            .get(code)
            .cloned()
            .unwrap_or_else(|| label(code))
    }
}

/// Unified import specification for both explicit `RecordType` contributions
/// and auto-discovered `agent_api` create/load contracts (ADR 39).
#[derive(Clone, Debug)]
pub(crate) struct ImportSpec {
    pub capability: &'static str,
    pub create: &'static str,
    pub duplicates: Option<&'static Duplicates>,
    pub references: &'static [Reference],
}

/// A record type (explicit or auto-discovered) as boot accepted it.
pub(crate) struct Registered {
    pub custom: Option<&'static crate::CustomImport>,
    pub key: &'static str,
    pub owner_module: &'static str,
    pub label: String,
    pub table: Option<&'static str>,
    pub record_kind: Option<&'static str>,
    pub path: Option<&'static str>,
    /// JSON pointer to the created record's ID inside the create result (`"/id"`).
    pub id_pointer: String,
    pub company_scoped: bool,
    pub keep_desk: bool,
    pub definition: Option<&'static RecordType>,
    pub import: Option<ImportSpec>,
    pub fields: Vec<Field>,
    pub supports_csv: bool,
    pub in_picker: bool,
    pub input_schema: Value,
    /// The create grant remains required on enriched imports.
    pub create_capability: Option<&'static str>,
    pub enrichment: Vec<&'static str>,
    pub withheld_fields: std::collections::BTreeSet<String>,
    pub nested_fields: BTreeMap<String, std::collections::BTreeSet<String>>,
    pub field_tables: BTreeMap<&'static str, &'static str>,
    pub results: Option<&'static crate::ImportResults>,
    pub row_keys: Option<RowKeys>,
    pub duplicate_conflict: Option<&'static ImportDuplicateConflict>,
    pub undo: Option<&'static crate::ImportUndo>,
    /// The update contract's field properties.
    pub update_fields: Vec<String>,
    /// Create fields the update takes beside the record's fields object.
    pub update_beside: Vec<String>,
    /// The fields a bulk update may set, and every field property of its
    /// update contract (kept from the record when not the one set).
    pub bulk_fields: Vec<Field>,
    pub bulk_update_fields: Vec<String>,
    /// Read contracts that take a `limit`, asked for two so several matches show.
    pub limited: BTreeMap<&'static str, bool>,
}

impl Registered {
    pub(crate) fn retains_work_company(&self) -> bool {
        self.company_scoped || self.keep_desk
    }

    pub(crate) fn validate_company(&self, named: Option<i64>) -> Result<(), crate::WriteError> {
        if self.keep_desk && named.is_some() {
            return Err(crate::refused(
                "company_id",
                "This type uses your selected desk. Omit company_id.",
            ));
        }
        Ok(())
    }

    pub async fn restrictions_for(
        &self,
        client: &impl tokio_postgres::GenericClient,
        scope: &bilibi_tenancy::Scope,
    ) -> bilibi_database::Result<std::collections::HashSet<String>> {
        self.restrictions(&bilibi_authz::fields::restricted(client, scope).await?)
    }

    pub fn restrictions(
        &self,
        restricted: &BTreeMap<String, std::collections::HashSet<String>>,
    ) -> bilibi_database::Result<std::collections::HashSet<String>> {
        let mut fields = match self.table {
            Some(table) => bilibi_authz::fields::for_table(table, restricted)?,
            None => Default::default(),
        };
        for (&field, &table) in &self.field_tables {
            if bilibi_authz::fields::for_table(table, restricted)?.contains(field) {
                fields.insert(field.to_owned());
            } else {
                fields.remove(field);
            }
        }
        Ok(fields)
    }

    /// Whether `field` or any segment of a flattened dot-path (such as
    /// `address.phone`) is withheld or restricted for this viewer.
    pub fn path_restricted(
        &self,
        field: &str,
        restrictions: &std::collections::HashSet<String>,
    ) -> bool {
        self.withheld_fields.contains(field)
            || restrictions.contains(field)
            || field.split('.').any(|segment| {
                self.withheld_fields.contains(segment) || restrictions.contains(segment)
            })
    }

    pub fn field_restricted(
        &self,
        field: &str,
        fixed: Option<&str>,
        restrictions: &std::collections::HashSet<String>,
    ) -> bool {
        self.path_restricted(field, restrictions)
            || fixed.is_some_and(|fixed| {
                self.nested_fields.get(field).is_some_and(|names| {
                    let blocked = names.iter().filter(|name| restrictions.contains(*name));
                    crate::mapping::fixed_contains_restricted(fixed, blocked)
                })
            })
    }

    pub fn source_key_restricted(
        &self,
        mapping: &crate::Mapping,
        value: &str,
        restrictions: &std::collections::HashSet<String>,
    ) -> bool {
        mapping.source_key.as_deref().is_some_and(|column| {
            self.field_restricted(column, Some(value), restrictions)
                || mapping.fields.iter().any(|entry| {
                    entry.column.as_deref() == Some(column)
                        && self.field_restricted(&entry.field, Some(value), restrictions)
                })
        })
    }

    pub fn value_restricted(
        &self,
        field: &str,
        value: &Value,
        restrictions: &std::collections::HashSet<String>,
    ) -> bool {
        self.path_restricted(field, restrictions)
            || self.nested_fields.get(field).is_some_and(|names| {
                crate::mapping::contains_restricted(value, &|name| {
                    names.contains(name) && restrictions.contains(name)
                })
            })
    }

    pub fn import(&self) -> bilibi_database::Result<&ImportSpec> {
        self.import.as_ref().ok_or(bilibi_database::Error::NotFound)
    }
    pub fn record_type(&self) -> Option<&'static RecordType> {
        self.definition
    }
    pub fn id_property(&self) -> &'static str {
        self.definition.map_or("id", |record| record.id)
    }

    pub async fn authorize_import(
        &self,
        client: &impl tokio_postgres::GenericClient,
        scope: &bilibi_tenancy::Scope,
    ) -> bilibi_database::Result<()> {
        let import = self.import()?;
        bilibi_authz::authorize_key(client, scope, import.capability).await?;
        if let Some(capability) = self.create_capability {
            bilibi_authz::authorize_key(client, scope, capability).await?;
        }
        Ok(())
    }
}

fn invalid(entry: &Entry, reason: impl std::fmt::Display) -> RegistryError {
    RegistryError::Contribution(format!(
        "import record type {} at {}:{} {reason}",
        entry.id, entry.provenance.source, entry.provenance.line
    ))
}

fn shape(entry: &Entry) -> bilibi_module_registry::Result<()> {
    let record = entry.get::<RecordType>()?;
    let name = entry
        .id
        .strip_prefix(entry.provenance.module)
        .and_then(|rest| rest.strip_prefix('.'));
    let name_valid = name.is_some_and(|name| {
        !name.is_empty()
            && name.len() <= 60
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
    });
    let text = |value: &str, max: usize| !value.trim().is_empty() && value.chars().count() <= max;
    if !name_valid
        || !text(record.label, 80)
        || !text(record.table, 200)
        || record
            .path
            .is_some_and(|path| !path.starts_with('/') || path.matches("{id}").count() != 1)
        || !text(record.id, 100)
        || (record.import.is_none() && record.export.is_none() && record.bulk_update.is_none())
        || record.import.as_ref().is_some_and(|import| {
            import.references.iter().any(|reference| {
                reference.parent.is_none() && reference.lookup.is_none()
                    || reference
                        .lookup
                        .as_ref()
                        .is_some_and(|lookup| !text(lookup.noun, 60) || !text(lookup.by, 100))
            })
        })
    {
        return Err(invalid(entry, "is malformed: name it <module>.<name>, give a label, table, id property, at least one operation, a path with one {id}, and a parent or lookup for each reference"));
    }
    Ok(())
}
inventory::submit! { Consumer::new::<RecordType>(RECORD_TYPES, "base/bulk_data", |entries| entries.iter().try_for_each(shape)) }

pub(super) fn properties(schema: &Value) -> Option<&serde_json::Map<String, Value>> {
    schema.get("properties")?.as_object()
}
pub(super) fn required(schema: &Value) -> Vec<&str> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}
/// "work_email" reads "Work email"; "assignee_user_id" reads "Assignee".
pub(super) fn label(name: &str) -> String {
    let trimmed = name
        .strip_suffix("_user_id")
        .or_else(|| name.strip_suffix("_id"))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(name);
    let words = trimmed.replace('_', " ");
    let mut chars = words.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}
/// A contract property as a field a value can fill.
pub(super) fn field(name: &str, schema: &Value, required: bool) -> Option<Field> {
    Some(field_with_kind(name, schema, required, kind(schema)?))
}

pub(super) fn field_with_kind(name: &str, schema: &Value, required: bool, kind: Kind) -> Field {
    Field {
        name: name.to_owned(),
        label: schema
            .get("title")
            .and_then(Value::as_str)
            .map_or_else(|| label(name), str::to_owned),
        kind,
        required,
        choices: schema
            .get("enum")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        choice_labels: BTreeMap::new(),
        reference: None,
        structure: None,
        blocked_properties: Default::default(),
        synonyms: schema
            .get("x-bilibi-headers")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        default: schema.get("default").cloned(),
    }
}

/// A header or field name reduced to its letters and digits, in lower case.
pub(crate) fn header_key(text: &str) -> String {
    text.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
/// Whether a list read takes integer `page` and `page_size`.
fn paged(list: &RegisteredOperation) -> bool {
    properties(&list.input).is_some_and(|p| {
        ["page", "page_size"].iter().all(|name| {
            p.get(*name)
                .and_then(|schema| schema.get("type"))
                .and_then(Value::as_str)
                == Some("integer")
        })
    })
}
fn takes_limit(read: &RegisteredOperation) -> bool {
    properties(&read.input).is_some_and(|p| p.contains_key("limit"))
}
/// A type's duplicate matching checked against its owner's contracts: the
/// update's field properties, the create fields it takes beside them and
/// whether the read takes a `limit`.
fn matching(
    jobs: &JobContracts,
    module: &str,
    fields: &[Field],
    duplicates: &Duplicates,
) -> Result<(Vec<String>, Vec<String>, bool), String> {
    let read = jobs.readable(duplicates.read).map_err(|error| {
        format!(
            "names {}, which is not a read contract open to the job door ({error})",
            duplicates.read
        )
    })?;
    let update = jobs.writable(duplicates.update).map_err(|error| {
        format!(
            "names {}, which a queued job cannot call ({error}): it must be a registered reviewed write, open to the job door, with no step-up",
            duplicates.update
        )
    })?;
    if read.provenance.module != module || update.provenance.module != module {
        return Err("names a duplicates read or update contract of another module".into());
    }
    let read_properties = properties(&read.input).cloned().unwrap_or_default();
    if duplicates.fields.is_empty()
        || duplicates.fields.iter().any(|name| {
            !fields.iter().any(|field| field.name == *name) || !read_properties.contains_key(*name)
        })
    {
        return Err(
            "matches on a field the create contract or the duplicates read does not take".into(),
        );
    }
    if properties(&update.input).is_none_or(|properties| properties.is_empty()) {
        return Err("names an update contract whose input has no properties".into());
    }
    let Some((_, names)) = update_holder(
        update,
        duplicates.update_id,
        duplicates.update_version,
        duplicates.update_fields,
    ) else {
        return Err(format!(
            "names an id, version or fields property ({:?}) {} does not take",
            duplicates.update_fields, duplicates.update
        ));
    };
    let beside = fields
        .iter()
        .map(|field| &field.name)
        .filter(|name| {
            !duplicates.update_fields.is_empty()
                && ![
                    duplicates.update_id,
                    duplicates.update_version,
                    duplicates.update_fields,
                ]
                .contains(&name.as_str())
                && properties(&update.input).is_some_and(|p| p.contains_key(*name))
        })
        .cloned()
        .collect();
    Ok((names, beside, takes_limit(read)))
}
/// An update contract's fields: the object under `fields`, or the input
/// itself without its id and version when `fields` is empty.
fn update_holder<'u>(
    update: &'u RegisteredOperation,
    id: &str,
    version: &str,
    fields: &str,
) -> Option<(&'u serde_json::Map<String, Value>, Vec<String>)> {
    let top = properties(&update.input)?;
    if !top.contains_key(id) || !top.contains_key(version) {
        return None;
    }
    let holder = if fields.is_empty() {
        top
    } else {
        properties(top.get(fields)?)?
    };
    let names = holder
        .keys()
        .filter(|name| !fields.is_empty() || (*name != id && *name != version))
        .cloned()
        .collect();
    Some((holder, names))
}
fn kind(schema: &Value) -> Option<Kind> {
    match schema.get("type")?.as_str()? {
        "string" if schema.get("format").and_then(Value::as_str) == Some("date") => {
            Some(Kind::Date)
        }
        "string" => Some(Kind::Text),
        "integer" => Some(Kind::Integer),
        "number" => Some(Kind::Number),
        "boolean" => Some(Kind::Boolean),
        _ => None,
    }
}

/// Validate explicit contributions and discover the remaining job-callable imports.
pub(crate) fn register(
    catalog: &Catalog,
    jobs: &JobContracts,
    records: &Records,
) -> bilibi_module_registry::Result<BTreeMap<&'static str, Registered>> {
    let vocabulary = bilibi_authz::vocabulary::Vocabulary::from_catalog(catalog)?;
    let entries = catalog.entries::<RecordType>(RECORD_TYPES)?;
    let grid = bilibi_grid::installed()?;
    let mut types = BTreeMap::new();
    for entry in entries {
        shape(entry)?;
        let record = entry.get::<RecordType>()?;
        let module = entry.provenance.module;
        let table = grid
            .table(record.table)
            .ok_or_else(|| invalid(entry, format!("names unknown Grid table {}", record.table)))?;
        let company_scoped = table.source().company_scoped;
        let own = |operation: &RegisteredOperation, what: &str| {
            if operation.provenance.module == module {
                Ok(())
            } else {
                Err(invalid(
                    entry,
                    format!(
                        "names {what} {} of another module",
                        operation.definition.key
                    ),
                ))
            }
        };
        let writable = |key: &str| {
            jobs.writable(key).map_err(|error| {
                invalid(entry, format!("names {key}, which a queued job cannot call ({error}): it must be a registered reviewed write, open to the job door, with no step-up"))
            })
        };
        let readable = |key: &str| {
            jobs.readable(key).map_err(|error| {
                invalid(
                    entry,
                    format!(
                        "names {key}, which is not a read contract open to the job door ({error})"
                    ),
                )
            })
        };
        let capability = |key: &str, company_scoped: bool| match vocabulary.capabilities.get(key) {
            Some(owned)
                if owned.provenance.module == module
                    && owned.definition.audience == bilibi_authz::Audience::Tenant
                    && owned.definition.company_scoped == company_scoped =>
            {
                Ok(())
            }
            _ => Err(invalid(
                entry,
                format!(
                    "names capability {key}, which {module} does not declare as a {} capability",
                    if company_scoped {
                        "company-scoped"
                    } else {
                        "tenant-wide"
                    }
                ),
            )),
        };
        if let Some(import) = &record.import {
            capability(import.capability, company_scoped)?;
        }
        if let Some(export) = &record.export {
            capability(export.capability, company_scoped)?;
            let list = readable(export.list)?;
            own(list, "list contract")?;
            if !paged(list) {
                return Err(invalid(
                    entry,
                    format!(
                        "names list contract {}, which does not take integer page and page_size",
                        export.list
                    ),
                ));
            }
        }
        let mut fields = Vec::new();
        let mut create_capability = None;
        let mut update_fields = Vec::new();
        let mut update_beside = Vec::new();
        let mut limited = BTreeMap::new();
        let mut input_schema = Value::Null;
        if let Some(import) = &record.import {
            let create = writable(import.create)?;
            own(create, "create contract")?;
            input_schema = create.input.clone();
            create_capability = (create.definition.capability != import.capability)
                .then_some(create.definition.capability);
            let create_properties = properties(&create.input).ok_or_else(|| {
                invalid(
                    entry,
                    "names a create contract whose input has no properties",
                )
            })?;
            let mandatory = required(&create.input);
            fields = create_properties
                .iter()
                .filter_map(|(name, schema)| {
                    field(name, schema, mandatory.contains(&name.as_str()))
                })
                .collect();
            // Required fields first, then by name.
            fields.sort_by(|a, b| b.required.cmp(&a.required).then(a.name.cmp(&b.name)));
            if let Some(missing) = mandatory
                .iter()
                .find(|name| !fields.iter().any(|field| field.name == **name))
            {
                return Err(invalid(
                    entry,
                    format!(
                        "cannot import: required field {missing} is not a scalar a column can fill"
                    ),
                ));
            }
            if let Some(duplicates) = &import.duplicates {
                let (names, beside, limit) = matching(jobs, module, &fields, duplicates)
                    .map_err(|why| invalid(entry, why))?;
                update_fields = names;
                update_beside = beside;
                limited.insert(duplicates.read, limit);
            }
        }
        let (mut bulk_fields, mut bulk_update_fields) = (Vec::new(), Vec::new());
        if let Some(bulk) = &record.bulk_update {
            if company_scoped {
                return Err(invalid(
                    entry,
                    "bulk update requires a tenant-wide Grid table",
                ));
            }
            capability(bulk.capability, false)?;
            let list = readable(bulk.list)?;
            own(list, "bulk update list contract")?;
            if !paged(list) {
                return Err(invalid(
                    entry,
                    format!(
                        "names list contract {}, which does not take integer page and page_size",
                        bulk.list
                    ),
                ));
            }
            let get = readable(bulk.get)?;
            own(get, "bulk update read")?;
            if !properties(&get.input).is_some_and(|p| p.contains_key(bulk.get_id)) {
                return Err(invalid(
                    entry,
                    format!(
                        "names read {} by {}, which it does not take",
                        bulk.get, bulk.get_id
                    ),
                ));
            }
            let update = writable(bulk.update)?;
            own(update, "bulk update contract")?;
            let Some((holder, names)) = update_holder(
                update,
                bulk.update_id,
                bulk.update_version,
                bulk.update_fields,
            ) else {
                return Err(invalid(
                    entry,
                    format!(
                        "names an id, version or fields property ({:?}) {} does not take",
                        bulk.update_fields, bulk.update
                    ),
                ));
            };
            let fields_schema = if bulk.update_fields.is_empty() {
                Some(&update.input)
            } else {
                properties(&update.input).and_then(|p| p.get(bulk.update_fields))
            };
            let mandatory = fields_schema.map(required).unwrap_or_default();
            for name in bulk.fields {
                let Some(found) = holder
                    .get(*name)
                    .and_then(|schema| field(name, schema, mandatory.contains(name)))
                else {
                    return Err(invalid(
                        entry,
                        format!(
                            "updates {name} in bulk, which is not a scalar field of {}",
                            bulk.update
                        ),
                    ));
                };
                bulk_fields.push(found);
            }
            if bulk_fields.is_empty() {
                return Err(invalid(entry, "offers a bulk update with no fields"));
            }
            bulk_update_fields = names;
        }
        for reference in record.import.iter().flat_map(|import| import.references) {
            let Some(field) = fields
                .iter_mut()
                .find(|field| field.name == reference.field)
            else {
                return Err(invalid(
                    entry,
                    format!(
                        "refers through {}, which the create contract does not take",
                        reference.field
                    ),
                ));
            };
            if !matches!(field.kind, Kind::Integer | Kind::Text) {
                return Err(invalid(
                    entry,
                    format!("refers through {}, which is not an id", reference.field),
                ));
            }
            field.reference = Some(reference);
            if let Some(lookup) = &reference.lookup {
                let read = readable(lookup.read)?;
                limited.insert(read.definition.key, takes_limit(read));
                if !properties(&read.input).is_some_and(|p| p.contains_key(lookup.by)) {
                    return Err(invalid(
                        entry,
                        format!(
                            "looks {} up by {}, which {} does not take",
                            reference.field, lookup.by, lookup.read
                        ),
                    ));
                }
            }
        }
        let record_kind = records
            .kinds()
            .find(|kind| kind.table == record.table)
            .map(|kind| kind.key);
        let import_spec = record.import.as_ref().map(|import| ImportSpec {
            capability: import.capability,
            create: import.create,
            duplicates: import.duplicates.as_ref(),
            references: import.references,
        });
        let supports_csv = import_spec.is_some();
        types.insert(
            entry.id,
            Registered {
                custom: None,
                key: entry.id,
                owner_module: module,
                label: record.label.to_owned(),
                table: Some(record.table),
                record_kind,
                path: record.path,
                id_pointer: format!("/{}", record.id),
                company_scoped,
                keep_desk: false,
                definition: Some(record),
                import: import_spec,
                fields,
                supports_csv,
                in_picker: true,
                input_schema,
                create_capability,
                enrichment: Vec::new(),
                withheld_fields: Default::default(),
                nested_fields: BTreeMap::new(),
                field_tables: BTreeMap::new(),
                results: None,
                row_keys: None,
                duplicate_conflict: None,
                undo: None,
                update_fields,
                update_beside,
                bulk_fields,
                bulk_update_fields,
                limited,
            },
        );
    }
    let results = catalog.entries::<crate::ImportResults>(crate::IMPORT_RESULTS)?;
    super::discovery::register(jobs, records, grid, &vocabulary, results, &mut types);
    for entry in catalog.entries::<KeepDesk>(KEEP_DESK)? {
        let Some(registered) = types.get_mut(entry.id).filter(|registered| {
            registered.owner_module == entry.provenance.module && !registered.company_scoped
        }) else {
            return Err(invalid(
                entry,
                "must name a tenant-wide bulk type of the same module",
            ));
        };
        registered.keep_desk = true;
    }
    for entry in catalog.entries::<ImportMatching>(IMPORT_MATCHING)? {
        let declared = entry.get::<ImportMatching>()?;
        let Some(registered) = types.get_mut(entry.id).filter(|registered| {
            registered.definition.is_none() && registered.owner_module == entry.provenance.module
        }) else {
            return Err(invalid(
                entry,
                "must add matching to its owner's create-contract type",
            ));
        };
        let (names, beside, limit) = matching(
            jobs,
            entry.provenance.module,
            &registered.fields,
            &declared.duplicates,
        )
        .map_err(|why| invalid(entry, why))?;
        registered.update_fields = names;
        registered.update_beside = beside;
        registered.limited.insert(declared.duplicates.read, limit);
        registered.row_keys = Some(declared.keys);
        if let Some(import) = &mut registered.import {
            import.duplicates = Some(&declared.duplicates);
        }
    }
    for entry in catalog.entries::<ImportDuplicateConflict>(IMPORT_DUPLICATE_CONFLICTS)? {
        let conflict = entry.get::<ImportDuplicateConflict>()?;
        let Some(registered) = types.get_mut(entry.id).filter(|registered| {
            registered.owner_module == entry.provenance.module
                && registered
                    .import
                    .as_ref()
                    .is_some_and(|import| import.duplicates.is_some())
        }) else {
            return Err(invalid(
                entry,
                "must guard duplicate matching on its owner's import record type",
            ));
        };
        if conflict.keys.is_some() != conflict.candidate.is_some() {
            return Err(invalid(
                entry,
                "must provide both keys and candidate together, or neither",
            ));
        }
        registered.duplicate_conflict = Some(conflict);
    }
    super::custom::register(catalog, jobs, &mut types)?;
    for entry in results {
        let registered = types
            .get_mut(entry.id)
            .ok_or_else(|| crate::result::invalid(entry))?;
        if registered.import.is_none() || registered.owner_module != entry.provenance.module {
            return Err(crate::result::invalid(entry));
        }
        registered.results = Some(entry.get::<crate::ImportResults>()?);
    }
    for entry in catalog.entries::<crate::ImportUndo>(crate::IMPORT_UNDO)? {
        let undo = crate::undo::check(entry)?;
        let registered = types
            .get_mut(entry.id)
            .ok_or_else(|| crate::undo::invalid(entry, "does not name an import record type"))?;
        if registered.import.is_none() {
            return Err(crate::undo::invalid(
                entry,
                "names a record type that does not support import",
            ));
        }
        if registered.owner_module != entry.provenance.module {
            return Err(crate::undo::invalid(
                entry,
                "must name a record type of the same module",
            ));
        }
        let operation = jobs.writable(undo.delete).map_err(|error| {
            crate::undo::invalid(
                entry,
                format!(
                    "names {}, which a queued job cannot call ({error})",
                    undo.delete
                ),
            )
        })?;
        if operation.provenance.module != entry.provenance.module {
            return Err(crate::undo::invalid(
                entry,
                format!("names removal operation {} of another module", undo.delete),
            ));
        }
        let input = properties(&operation.input).ok_or_else(|| {
            crate::undo::invalid(
                entry,
                "names a removal operation whose input has no properties",
            )
        })?;
        if !input.contains_key("run_id")
            || !input.contains_key(undo.delete_id)
            || !input.contains_key(undo.delete_version)
        {
            return Err(crate::undo::invalid(
                entry,
                format!(
                    "names run_id, id or version properties that {} does not take",
                    undo.delete
                ),
            ));
        }
        registered.undo = Some(undo);
    }
    for registered in types.values() {
        for reference in registered
            .import
            .iter()
            .flat_map(|import| import.references)
        {
            if let Some(parent) = reference.parent {
                if !types
                    .get(parent)
                    .is_some_and(|parent| parent.import.is_some())
                {
                    return Err(RegistryError::Contribution(format!(
                        "import record type {} names parent {parent}, which is not an import record type",
                        registered.key
                    )));
                }
            }
        }
    }
    Ok(types)
}
