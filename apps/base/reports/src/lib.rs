//! Operator-built reports (BelimbingProject/bilibi#128): saved questions
//! over Grid tables, shared by definition and run as each reader. The facade is [`Reports`] (service [`SERVICE`]); pages and
//! agents both reach it through the operation contracts in
//! `agent_operations.rs`. Contract: `README.md`.
mod agent_operations;
mod builtin;
mod contributions;
mod definition;
mod export;
mod exports;
mod listing;
mod oversight;
mod schedules;
mod store;
mod web;
mod wording;

#[doc(hidden)]
pub use bilibi_module_registry::{Contribution, Provenance};
pub use builtin::{Builtin, BUILTINS};
pub use contributions::{AUTHOR, EXPORT, MANAGE, SCHEDULE, SHARE, VIEW};
pub use definition::{
    Definition, FilterDef, GroupingDef, Kind, MeasureDef, SortDef, CHARTS, MAX_COLUMNS,
};
pub use export::{File, Format};
pub use exports::Prepared;
#[doc(hidden)]
pub use inventory;
pub use oversight::ChildOutcome;
pub use schedules::{Frequency, Plan, Subscription};
pub use store::Report;

use bilibi_agent_api::schema::FieldErrors;
use bilibi_database::{Change, Db, Error, MutationTransaction};
use bilibi_datetime::DisplayPolicy;
use bilibi_grid::{Catalog, Column, FieldType, Filter, PageSpec, QueryError, SummarySpec, Test};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

pub const SERVICE: &str = "base/reports.reports";
const DOWNLOAD: &str = "base/reports.export";
const EXPORTED: &str = "base/reports.exported";
const PREPARER: &str = "base/reports.preparer";
const EXPORT_ENDED: &str = "base/reports.export_ended";
const SWEEPER: &str = "base/reports.sweeper";
const DELIVERER: &str = "base/reports.deliverer";
const MIGRATIONS: [(&str, &str); 9] = [
    (
        "base-reports-001-reports",
        include_str!("../migrations/001-reports.sql"),
    ),
    (
        "base-reports-002-matrix",
        include_str!("../migrations/002-matrix.sql"),
    ),
    (
        "base-reports-003-exports",
        include_str!("../migrations/003-exports.sql"),
    ),
    (
        "base-reports-004-subscriptions",
        include_str!("../migrations/004-subscriptions.sql"),
    ),
    (
        "base-reports-005-export-access",
        include_str!("../migrations/005-export-access.sql"),
    ),
    (
        "base-reports-006-subscription-company",
        include_str!("../migrations/006-subscription-company.sql"),
    ),
    (
        "base-reports-007-subscription-people",
        include_str!("../migrations/007-subscription-people.sql"),
    ),
    (
        "base-reports-008-reference-names",
        include_str!("../migrations/008-reference-names.sql"),
    ),
    (
        "base-reports-009-delivery-sweep",
        include_str!("../migrations/009-delivery-sweep.sql"),
    ),
];
const KIND: &str = "base_report";
/// Columns offered to a builder for one record type, at most.
const MAX_OFFERED: usize = 300;
/// Roles one report is shared with, at most.
const MAX_SHARE_ROLES: usize = 50;
/// Staff a schedule's form offers as extra recipients, at most; a page of
/// holders read at once.
const OFFERED_PEOPLE: usize = 500;
/// Pages of `reports.view` holders read for that offer, at most.
const PEOPLE_PAGES: usize = 4;

/// Why a report request was refused; pages and agents show the message.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    #[error("invalid report")]
    Invalid(FieldErrors),
    #[error("This report does not exist or is not shared with you.")]
    NotFound,
    #[error("You do not have permission to do this.")]
    Forbidden,
    #[error("Only the report's author can change it. Copy it to make your own.")]
    NotOwner,
    #[error("The report changed since you opened it. Reload and try again.")]
    Conflict,
    #[error("You cannot read this report's record type.")]
    Unreadable,
    #[error("This report filters on {0}, which you cannot see, so it cannot run for you.")]
    HiddenFilter(String),
    /// A Grid bound (too many groups, the cost bound, a filter value that
    /// does not fit): the message is the reader's to see.
    #[error("{0}")]
    Refused(String),
    /// Over the read's cost or time bound: a prepared export, which runs in
    /// the background under the larger bounds, may still produce it.
    #[error(
        "This report is too heavy to show here ({0}). Prepare it as an export instead; it runs in the background and the bell says when it is ready."
    )]
    TooHeavy(&'static str),
    #[error(transparent)]
    Database(#[from] Error),
}
type Outcome<T> = Result<T, ReportError>;

/// What a create, update or copy saves.
#[derive(Clone, Debug)]
pub struct Draft {
    pub name: String,
    pub description: String,
    pub record_type: String,
    pub kind: Kind,
    pub definition: Definition,
}

/// What a reader passes to a run: answers to "ask when run" filters (by
/// filter position) and drill-down filters added on top.
#[derive(Clone, Debug, Default)]
pub struct RunInput {
    pub answers: BTreeMap<usize, Value>,
    pub drill: Vec<FilterDef>,
    /// Rows reports: the page, from 0.
    pub page: usize,
    /// A summary or matrix read as the rows behind it (a drill-down): its
    /// label field, groupings and measured columns, page by page.
    pub as_rows: bool,
    /// A prepared export or scheduled delivery: the background bounds apply
    /// instead of the interactive ones.
    pub background: bool,
}

/// A record type with the area that owns it, derived from the module that
/// declared its Grid table: `core/company` and `base/...` are Core, a Domain's
/// module is that Domain.
#[derive(Clone, Debug)]
pub struct RecordSource {
    pub id: String,
    pub label: String,
    /// The owning container (`core`, `finance`), the filter's value.
    pub area: String,
    pub area_label: String,
}

/// `(container, label)` of a module ID: Base and Core modules are "Core";
/// a Domain reads as its container with short words in capitals (`cx` is CX).
fn area_of(module: &str) -> (String, String) {
    let container = module.split_once('/').map_or(module, |(c, _)| c);
    if matches!(container, "base" | "core") {
        return ("core".into(), "Core".into());
    }
    let label = container
        .split('_')
        .map(|word| {
            if word.len() <= 2 {
                word.to_uppercase()
            } else {
                let mut chars = word.chars();
                chars.next().map_or(String::new(), |c| {
                    c.to_uppercase().collect::<String>() + chars.as_str()
                })
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    (container.to_owned(), label)
}

/// One column of a result, as the reader's catalog names it.
#[derive(Clone, Debug, Serialize)]
pub struct ColumnInfo {
    pub spec: String,
    pub label: String,
    pub ty: &'static str,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub(crate) struct ReferenceName {
    kind: String,
    id: String,
    label: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Run {
    #[serde(skip)]
    pub(crate) reference_names: Vec<ReferenceName>,
    pub report: Report,
    /// Live child outcomes, empty for an ordinary tenant report.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub oversight: Vec<ChildOutcome>,
    /// Column paths dropped because the reader cannot see them.
    pub left_out: Vec<String>,
    /// The reader's time zone the dates were read in.
    pub timezone: String,
    #[serde(flatten)]
    pub result: RunResult,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunResult {
    Rows {
        columns: Vec<ColumnInfo>,
        /// Each row: its key, then one cell per column.
        rows: Vec<(Value, Vec<Value>)>,
        /// Each row's resolved record, including its page and workspace module.
        pages: Vec<bilibi_records::Resolved>,
        total: i64,
        page: usize,
        page_size: usize,
        /// The definition's totals line: one sum per number column over
        /// every row, `null` for any other column.
        totals: Option<Vec<Value>>,
    },
    Summary {
        groupings: Vec<(ColumnInfo, Option<&'static str>)>,
        measures: Vec<(ColumnInfo, &'static str)>,
        /// Each line: keys, subtotal flag, row count, one value per measure.
        lines: Vec<(Vec<Value>, bool, i64, Vec<Value>)>,
        total: (i64, Vec<Value>),
        chart: Option<String>,
    },
}

pub struct Reports {
    oversight: Arc<bilibi_grid::OversightQueries>,
    settings: Arc<Settings>,
    display: Arc<DisplayPolicy>,
    records: Arc<bilibi_records::Records>,
    queue: Arc<bilibi_queue::Queue>,
    artifacts: Arc<bilibi_artifacts::Artifacts>,
    notifications: Arc<bilibi_notifications::NotificationBoundary>,
    authentication: Arc<bilibi_tenancy::Authentication>,
    mutations: Arc<bilibi_database::MutationBoundary>,
    mailer: Arc<bilibi_mail::Mailer>,
    templates: Arc<bilibi_templates::Templates>,
    locales: Arc<bilibi_locale::Locales>,
    directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    labels: Arc<bilibi_labels::Labels>,
    picklists: Arc<bilibi_picklists::PickLists>,
    /// The public origin emailed links point at (`APP_ORIGIN`).
    origin: String,
    builtins: Vec<&'static Builtin>,
}

fn field_errors(field: &str, message: impl Into<String>) -> FieldErrors {
    let mut errors = FieldErrors::new();
    errors.insert(field.into(), vec![message.into()]);
    errors
}

/// The pick-list whose codes a column shows: a field marked with one, as
/// itself or as a rollup that draws its codes (a list, least, most or latest).
fn picklist(column: &Column) -> Option<&'static str> {
    use bilibi_grid::Agg;
    let list = column.field?.picklist?;
    matches!(
        column.agg,
        None | Some(Agg::List | Agg::Min | Agg::Max | Agg::Latest)
    )
    .then_some(list)
}

/// The pick-list service, once every Grid field's list is one a module
/// declares: a misspelt key would otherwise only show when a report runs.
fn picklists(
    picklists: Arc<bilibi_picklists::PickLists>,
) -> Result<Arc<bilibi_picklists::PickLists>, bilibi_module_registry::RegistryError> {
    let installed = bilibi_grid::installed()
        .map_err(|error| bilibi_module_registry::RegistryError::Contribution(error.to_string()))?;
    for table in installed.tables() {
        for field in table.fields() {
            if let Some(list) = field.picklist.filter(|list| picklists.list(list).is_err()) {
                return Err(bilibi_module_registry::RegistryError::Contribution(
                    format!(
                        "Grid field {}.{} names pick-list {list}, which no module declares",
                        table.id(),
                        field.id
                    ),
                ));
            }
        }
    }
    Ok(picklists)
}

fn type_key(ty: FieldType) -> &'static str {
    match ty {
        FieldType::Integer => "integer",
        FieldType::Float => "float",
        FieldType::Decimal => "decimal",
        FieldType::String => "string",
        FieldType::Boolean => "boolean",
        FieldType::Date => "date",
        FieldType::DateTime => "datetime",
        FieldType::Enum => "choice",
    }
}

fn info(column: &Column) -> ColumnInfo {
    ColumnInfo {
        spec: column.spec.clone(),
        label: column.label.clone(),
        ty: type_key(column.ty),
    }
}

/// A form's or agent's text, typed for the column: numbers for a number
/// column, yes/no for a boolean one, text otherwise.
fn typed(value: &Value, ty: FieldType) -> Value {
    let Value::String(text) = value else {
        return value.clone();
    };
    match ty {
        FieldType::Integer => text
            .trim()
            .parse::<serde_json::Number>()
            .ok()
            .filter(|n| n.is_i64() || n.is_u64())
            .map_or_else(|| value.clone(), Value::Number),
        FieldType::Float | FieldType::Decimal => text
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or_else(|| value.clone(), Value::Number),
        FieldType::Boolean => match text.trim() {
            "true" | "yes" => Value::Bool(true),
            "false" | "no" => Value::Bool(false),
            _ => value.clone(),
        },
        _ => value.clone(),
    }
}

/// The columns a summary's drill-down lists: the record's name, then each
/// grouping and measured column once, within the rows bound.
fn behind(root: &bilibi_grid::Table, definition: &Definition) -> Vec<String> {
    let mut specs: Vec<String> = Vec::new();
    let candidates = root
        .label_field()
        .map(str::to_owned)
        .into_iter()
        .chain(definition.groupings.iter().map(|g| g.column.clone()))
        .chain(definition.measures.iter().map(|m| m.column.clone()));
    for spec in candidates {
        if !specs.contains(&spec) && specs.len() < MAX_COLUMNS {
            specs.push(spec);
        }
    }
    if specs.is_empty() {
        specs.push(root.key().to_owned());
    }
    specs
}

/// One saved or drill filter as a Grid filter on `column`, with the reader's
/// answer for an ask filter and text typed for the column. `None` when an
/// ask filter is left without a value.
fn typed_filter(
    filter: &FilterDef,
    answer: Option<&Value>,
    column: &Column,
) -> Result<Option<Filter>, &'static str> {
    Ok(filter.test(answer)?.map(|test| Filter {
        column: filter.column.clone(),
        test: match test {
            Test::Equals(v) => Test::Equals(typed(&v, column.ty)),
            Test::OneOf(vs) => Test::OneOf(vs.iter().map(|v| typed(v, column.ty)).collect()),
            Test::Range { min, max } => Test::Range {
                min: min.map(|v| typed(&v, column.ty)),
                max: max.map(|v| typed(&v, column.ty)),
            },
            other => other,
        },
    }))
}

/// A Grid refusal as the reader's message, or the database error it was.
fn grid(error: QueryError) -> ReportError {
    match error {
        QueryError::ForbiddenRoot => ReportError::Unreadable,
        QueryError::AuditCommitUnknown => ReportError::Refused(error.to_string()),
        error @ QueryError::AuditSummaryFailed { .. } => match Error::from(error) {
            Error::Refused(message) => ReportError::Refused(message),
            error => ReportError::Database(error),
        },
        QueryError::Database(error) => ReportError::Database(error),
        QueryError::Catalog(error) => ReportError::Database(error.into()),
        QueryError::TooHeavy(why) => ReportError::TooHeavy(why),
        QueryError::Limit(why) => ReportError::Refused(format!(
            "This report is too large to run ({why}). Add a filter or group more coarsely."
        )),
        QueryError::Column(spec, why) => ReportError::Refused(format!("Column {spec}: {why}")),
        QueryError::Unsupported(spec, why) => ReportError::Refused(format!("Column {spec}: {why}")),
    }
}

fn access_key(catalog: &Catalog, report: &Report, records: &bilibi_records::Records) -> String {
    let Some(root) = catalog.table(&report.record_type) else {
        return format!("{}:unreadable", report.version);
    };
    let d = &report.definition;
    let mut references = std::collections::BTreeSet::new();
    let mut live_subjects = root.subject().is_some();
    // Record reach narrows the rows read (ADR 30), so a changed reach on the
    // root or any table a column crosses changes what the reader sees. Only
    // reach narrower than all is recorded, so keys over tables without reach
    // stay as they were.
    let mut reach = std::collections::BTreeMap::new();
    let mut include_reach = |table: &bilibi_grid::Table| {
        if let Some(effective) = table.reach() {
            reach.insert(table.id(), effective.code());
        }
    };
    include_reach(root);
    let seen: String = d
        .columns
        .iter()
        .chain(d.groupings.iter().map(|g| &g.column))
        .chain(d.measures.iter().map(|m| &m.column))
        .chain(d.sort.iter().map(|s| &s.column))
        .chain(d.filters.iter().map(|f| &f.column))
        // A masked column still resolves; its values are read partial, so
        // masking it changes what the reader sees (ADR 05).
        .map(|spec| match catalog.resolve(root, spec) {
            Ok(column) => {
                for table in column
                    .hops
                    .iter()
                    .chain(&column.many)
                    .chain(&column.tail)
                    .filter_map(|link| catalog.table(link.to()))
                {
                    live_subjects |= table.subject().is_some();
                    include_reach(table);
                }
                if let Some(kind) = column.reference {
                    let readable = records
                        .kind(kind)
                        .is_some_and(|kind| catalog.table(kind.table).is_some());
                    references.insert(format!("ref:{}:{kind}:{}", column.spec, u8::from(readable)));
                    'r'
                } else if catalog.mask(&column).is_some() {
                    'm'
                } else {
                    '1'
                }
            }
            Err(_) => '0',
        })
        .collect();
    if live_subjects {
        return format!("{}:subject:live", report.version);
    }
    let mut key = format!(
        "{}:{seen}:{}",
        report.version,
        references.into_iter().collect::<Vec<_>>().join(":")
    );
    for (table, code) in reach {
        key.push_str(&format!(":reach:{table}={code}"));
    }
    key
}

impl Reports {
    async fn setting(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        key: &str,
    ) -> Result<usize, Error> {
        let value = self
            .settings
            .get(client, scope, settings_target(scope), key)
            .await?
            .value;
        value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(Error::Internal)
    }

    /// The read bounds for the reader's company: interactive, or the larger
    /// background pair.
    async fn bounds(
        &self,
        db: &Db,
        scope: &Scope,
        background: bool,
    ) -> Result<bilibi_grid::Bounds, Error> {
        let client = db.get().await?;
        self.bounds_on(&**client, scope, background).await
    }
    async fn bounds_on(
        &self,
        client: &dyn bilibi_tenancy::ReadClient,
        scope: &Scope,
        background: bool,
    ) -> Result<bilibi_grid::Bounds, Error> {
        let (ms, cost) = if background {
            (
                contributions::QUEUED_STATEMENT_MS_KEY,
                contributions::QUEUED_MAX_COST_KEY,
            )
        } else {
            (contributions::STATEMENT_MS_KEY, contributions::MAX_COST_KEY)
        };
        Ok(bilibi_grid::Bounds {
            statement_ms: u32::try_from(self.setting(client, scope, ms).await?)
                .map_err(|_| Error::Internal)?,
            max_cost: self.setting(client, scope, cost).await? as f64,
        })
    }

    /// One page of the reports the reader may run, searched by name and
    /// description, with the number that match. `record_types` narrows to
    /// reports over those record types (`None` keeps all). Needs `reports.view`.
    pub async fn page(
        &self,
        db: &Db,
        scope: &Scope,
        search: &str,
        record_types: Option<&[String]>,
        offset: u64,
        limit: u64,
    ) -> Outcome<(Vec<Report>, u64)> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, VIEW).await?;
        let clamp = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let (reports, total) = store::page(
            &**client,
            scope.tenant(),
            scope.user(),
            search,
            record_types,
            clamp(offset),
            clamp(limit),
        )
        .await?;
        Ok((reports, total.max(0) as u64))
    }

    /// One report the reader may run, with its definition.
    pub async fn get(&self, db: &Db, scope: &Scope, id: i64) -> Outcome<Report> {
        let client = db.get().await.map_err(Error::from)?;
        self.get_on(&**client, scope, id).await
    }
    async fn get_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Outcome<Report> {
        authorize(client, scope, VIEW).await?;
        match store::read(client, scope.tenant(), scope.user(), id, false).await {
            Err(Error::NotFound) => Err(ReportError::NotFound),
            other => Ok(other?),
        }
    }

    /// Checks the draft's shape, catalog and query for its author.
    /// A same-tenant probe may hit a size or cost bound without blocking
    /// the save. Oversight checks follow Grid's audited probe rules.
    pub async fn check(&self, db: &mut Db, scope: &Scope, draft: &Draft) -> Outcome<()> {
        Self::check_draft_shape(draft)?;
        let client = db.get_mut().await.map_err(Error::from)?;
        let transaction_timeout = std::time::Duration::from_secs(60);
        let result = async {
            let tx = tokio::time::timeout(transaction_timeout, client.transaction())
                .await
                .map_err(|_| Error::Internal)?
                .map_err(Error::from)?;
            self.check_draft_catalog(Some(&tx), scope, draft).await?;
            tokio::time::timeout(transaction_timeout, tx.commit())
                .await
                .map_err(|_| Error::Internal)?
                .map_err(Error::from)?;
            Ok(())
        }
        .await;
        if matches!(result, Err(ReportError::Database(_))) {
            // A timed-out statement may still be running on it.
            db.discard();
        }
        result
    }
    async fn check_draft(
        &self,
        tx: Option<&tokio_postgres::Transaction<'_>>,
        scope: &Scope,
        draft: &Draft,
    ) -> Outcome<()> {
        Self::check_draft_shape(draft)?;
        self.check_draft_catalog(tx, scope, draft).await
    }

    async fn check_mutation_draft(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &Draft,
    ) -> Outcome<()> {
        let result = self.check_draft(Some(tx.sql()), scope, draft).await;
        if draft.definition.oversight && matches!(result, Err(ReportError::Database(_))) {
            tx.poison();
        }
        result
    }

    fn check_draft_shape(draft: &Draft) -> Outcome<()> {
        let mut errors = FieldErrors::new();
        let name = draft.name.trim();
        if name.is_empty() || name.chars().count() > 120 {
            errors.insert("name".into(), vec!["must be 1 to 120 characters".into()]);
        }
        if draft.description.chars().count() > 1000 {
            errors.insert(
                "description".into(),
                vec!["must be at most 1000 characters".into()],
            );
        }
        if let Err(more) = draft.definition.check(draft.kind) {
            errors.extend(more);
        }
        if !errors.is_empty() {
            return Err(ReportError::Invalid(errors));
        }
        Ok(())
    }

    async fn check_draft_catalog(
        &self,
        tx: Option<&tokio_postgres::Transaction<'_>>,
        scope: &Scope,
        draft: &Draft,
    ) -> Outcome<()> {
        let catalog = if draft.definition.oversight {
            self.oversight
                .check_source(&draft.record_type)
                .map_err(grid)?;
            let tx = tx.ok_or(Error::Internal)?;
            self.oversight
                .builder_catalog_on(tx, scope, draft.kind == Kind::Rows)
                .await
                .map_err(grid)?
        } else {
            let tx = tx.ok_or(Error::Internal)?;
            Catalog::for_report(tx, scope)
                .await
                .map_err(|e| ReportError::Database(e.into()))?
        };
        let root = catalog.table(&draft.record_type).ok_or_else(|| {
            ReportError::Invalid(field_errors(
                "record_type",
                "is not a record type you can read",
            ))
        })?;
        let mut errors = FieldErrors::new();
        for spec in draft.definition.specs() {
            if let Err(error) = catalog.resolve(root, spec) {
                errors
                    .entry(format!("column {spec}"))
                    .or_default()
                    .push(error.to_string());
            }
        }
        let mut filters = Vec::new();
        for filter in &draft.definition.filters {
            let Ok(column) = catalog.resolve(root, &filter.column) else {
                continue;
            };
            match typed_filter(filter, None, &column) {
                Ok(typed) => filters.extend(typed),
                Err(why) => errors
                    .entry(format!("filter {}", filter.column))
                    .or_default()
                    .push(why.into()),
            }
        }
        if !errors.is_empty() {
            return Err(ReportError::Invalid(errors));
        }
        if draft.definition.oversight {
            // Every spec has resolved against live consent; execution uses
            // the same bounded audited path as a reader, never a child Scope.
            let tx = tx.ok_or(Error::Internal)?;
            let spec = if draft.kind == Kind::Rows {
                bilibi_grid::OversightSpec::Rows {
                    page: PageSpec {
                        bounds: self.bounds_on(tx, scope, false).await?,
                        filters,
                        sorts: draft.definition.sorts(),
                        timezone: "UTC".into(),
                        offset: 0,
                        limit: 1,
                    },
                    columns: draft.definition.columns.clone(),
                    pages: BTreeMap::new(),
                }
            } else {
                bilibi_grid::OversightSpec::Summary(SummarySpec {
                    bounds: self.bounds_on(tx, scope, false).await?,
                    filters,
                    groupings: draft.definition.groupings(),
                    measures: draft.definition.measures(),
                    min_count: draft.definition.min_count(),
                    timezone: "UTC".into(),
                    max_groups: bilibi_grid::MAX_RESULT_GROUPS,
                })
            };
            let probe = self
                .oversight
                .probe_on(tx, scope, &draft.record_type, &spec)
                .await
                .map_err(grid)?;
            if !probe {
                return Err(ReportError::Invalid(field_errors(
                    "definition",
                    "This question is not supported by any consenting child's catalog.",
                )));
            }
            return Ok(());
        }
        let tx = tx.ok_or(Error::Internal)?;
        let bounds = self.bounds_on(tx, scope, false).await?;
        let probe = self.probe(tx, scope, draft, filters, bounds).await;
        match probe {
            Ok(()) => Ok(()),
            Err(QueryError::Column(spec, error)) => Err(ReportError::Invalid(field_errors(
                &format!("column {spec}"),
                error.to_string(),
            ))),
            Err(QueryError::Unsupported(spec, why)) => Err(ReportError::Invalid(field_errors(
                &format!("column {spec}"),
                why,
            ))),
            Err(QueryError::ForbiddenRoot) => Err(ReportError::Invalid(field_errors(
                "record_type",
                "is not a record type you can read",
            ))),
            Err(QueryError::Limit(_) | QueryError::TooHeavy(_)) => Ok(()),
            Err(other) => Err(grid(other)),
        }
    }

    /// One page or one summary under the author's scope, to prove the shape.
    async fn probe(
        &self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        draft: &Draft,
        filters: Vec<Filter>,
        bounds: bilibi_grid::Bounds,
    ) -> Result<(), QueryError> {
        match draft.kind {
            Kind::Rows => {
                bilibi_grid::validate_projection_on(
                    tx,
                    scope,
                    &draft.record_type,
                    &draft.definition.columns,
                    bounds,
                )
                .await?;
                bilibi_grid::validate_page_on(
                    tx,
                    scope,
                    &draft.record_type,
                    &PageSpec {
                        bounds,
                        filters,
                        sorts: draft.definition.sorts(),
                        timezone: "UTC".into(),
                        offset: 0,
                        limit: 1,
                    },
                )
                .await
            }
            Kind::Summary | Kind::Matrix => {
                bilibi_grid::validate_summary_on(
                    tx,
                    scope,
                    &draft.record_type,
                    &SummarySpec {
                        bounds,
                        filters,
                        groupings: draft.definition.groupings(),
                        measures: draft.definition.measures(),
                        min_count: draft.definition.min_count(),
                        timezone: "UTC".into(),
                        max_groups: bilibi_grid::MAX_RESULT_GROUPS,
                    },
                )
                .await
            }
        }
    }

    /// The record types the reader can report on, as `(id, label)`, by label.
    /// Needs `reports.view`.
    pub async fn record_types(
        &self,
        db: &mut Db,
        scope: &Scope,
        oversight: bool,
    ) -> Outcome<Vec<(String, String)>> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, VIEW).await?;
        let words = self.labels.labels(&**client, scope).await?;
        db.release();
        let catalog = self.catalog(db, scope, oversight, false).await?;
        let mut types: Vec<_> = catalog
            .tables()
            .map(|table| {
                (
                    table.id().to_owned(),
                    words.record(table.id(), table.label()),
                )
            })
            .collect();
        types.sort_by(|a, b| a.1.cmp(&b.1));
        Ok(types)
    }

    /// The record types the reader can report on with the Domain or Core
    /// area that owns each, by label. Needs `reports.view`.
    pub async fn record_sources(&self, db: &mut Db, scope: &Scope) -> Outcome<Vec<RecordSource>> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, VIEW).await?;
        let words = self.labels.labels(&**client, scope).await?;
        db.release();
        let catalog = self.catalog(db, scope, false, false).await?;
        let mut sources: Vec<_> = catalog
            .tables()
            .map(|table| {
                let (area, area_label) = area_of(table.owner);
                RecordSource {
                    id: table.id().to_owned(),
                    label: words.record(table.id(), table.label()),
                    area,
                    area_label,
                }
            })
            .collect();
        sources.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
        Ok(sources)
    }

    /// The columns a report on `record_type` can use for this reader: the
    /// table's own fields, then each field of a table one link away. Fields
    /// the reader cannot see are not offered. Needs `reports.view`.
    pub async fn columns(
        &self,
        db: &mut Db,
        scope: &Scope,
        record_type: &str,
        oversight: bool,
    ) -> Outcome<Vec<ColumnInfo>> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, VIEW).await?;
        db.release();
        let catalog = self.catalog(db, scope, oversight, false).await?;
        let root = catalog.table(record_type).ok_or(ReportError::Unreadable)?;
        let mut specs: Vec<String> = root.visible_fields().map(|f| f.id.to_owned()).collect();
        for link in root.links() {
            if link.kind() != bilibi_grid::LinkKind::One {
                continue;
            }
            if let Some(target) = catalog.table(link.to()) {
                specs.extend(
                    target
                        .visible_fields()
                        .map(|f| format!("{}.{}", link.id(), f.id)),
                );
            }
        }
        Ok(specs
            .iter()
            .filter_map(|spec| catalog.resolve(root, spec).ok())
            .take(MAX_OFFERED)
            .map(|column| info(&column))
            .collect())
    }

    /// The most rows an export holds, for the reader's tenant.
    pub async fn export_rows(&self, db: &Db, scope: &Scope) -> Outcome<usize> {
        let client = db.get().await.map_err(Error::from)?;
        Ok(self
            .setting(&**client, scope, contributions::EXPORT_ROWS_KEY)
            .await?)
    }

    /// The tenant's roles an author may share with, as `(id, name)`. Needs
    /// `reports.share`: a role's name is all the sharer sees.
    pub async fn share_roles(&self, db: &Db, scope: &Scope) -> Outcome<Vec<(i64, String)>> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, SHARE).await?;
        Ok(store::roles(&**client, scope.tenant()).await?)
    }

    /// The staff who can run reports, as `(id, name)`, for choosing whom a
    /// schedule also goes to. Needs `reports.share`; at most
    /// [`OFFERED_PEOPLE`] are offered. Each page of holders is proved staff in
    /// one read, over at most [`PEOPLE_PAGES`] pages.
    pub async fn share_people(&self, db: &Db, scope: &Scope) -> Outcome<Vec<(i64, String)>> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, SHARE).await?;
        let mut accounts = Vec::new();
        let mut after = 0_i64;
        for _ in 0..PEOPLE_PAGES {
            let page =
                bilibi_authz::holder_page(&**client, scope, after, VIEW, OFFERED_PEOPLE as i64)
                    .await?;
            let Some(last) = page.last() else {
                break;
            };
            after = *last;
            accounts.extend(
                self.authentication
                    .live_staff(&**client, scope, &page)
                    .await?,
            );
            if accounts.len() >= OFFERED_PEOPLE || page.len() < OFFERED_PEOPLE {
                break;
            }
        }
        accounts.truncate(OFFERED_PEOPLE);
        let principals = accounts
            .iter()
            .filter_map(|id| {
                bilibi_principal_directory::PrincipalRef::new(
                    bilibi_principal_directory::PrincipalKind::User,
                    *id,
                )
                .ok()
            })
            .collect::<Vec<_>>();
        let names = self
            .directory
            .rank(
                &**client,
                scope,
                &principals,
                &bilibi_principal_directory::Query::default(),
            )
            .await
            .map_err(|_| Error::Internal)?;
        let mut people: Vec<(i64, String)> = principals
            .into_iter()
            .map(|principal| (principal.id(), names.label(principal)))
            .collect();
        people.sort_by_key(|(id, name)| (name.to_lowercase(), *id));
        Ok(people)
    }

    /// What this reader may see of a report now, as a key that changes when
    /// it does: its version, per column whether their catalog resolves it
    /// and whether they see it masked, and their record reach on the tables
    /// the columns cross.
    /// A cached drawing is reused only while this key holds, so a field
    /// restriction, a narrowed reach or a lost share shows at the next
    /// refresh, not the next run. Cheaper than a run: no Grid read. Needs
    /// `reports.view`.
    pub async fn access(&self, db: &Db, scope: &Scope, id: i64) -> Outcome<String> {
        self.access_report(db, scope, id)
            .await
            .map(|(_, access)| access)
    }

    async fn access_report(&self, db: &Db, scope: &Scope, id: i64) -> Outcome<(Report, String)> {
        let client = db.get().await.map_err(Error::from)?;
        authorize(&**client, scope, VIEW).await?;
        let report = match store::read(&**client, scope.tenant(), scope.user(), id, false).await {
            Err(Error::NotFound) => return Err(ReportError::NotFound),
            other => other?,
        };
        let access = if report.definition.oversight {
            self.oversight.prove(db, scope).await.map_err(grid)?;
            format!("{}:oversight:{}", report.version, jiff::Timestamp::now())
        } else {
            let catalog = Catalog::for_report(&**client, scope)
                .await
                .map_err(|e| ReportError::Database(e.into()))?;
            access_key(&catalog, &report, &self.records)
        };
        Ok((report, access))
    }

    /// One dashboard update shares a fresh catalog across all placed reports.
    /// Unplaced offers are read only while Customize is open.
    pub(crate) async fn dashboard_entries(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        placed: &[String],
        offers: bool,
    ) -> Outcome<Vec<(Report, String)>> {
        authorize(client, scope, VIEW).await?;
        let reports =
            store::dashboard(client, scope.tenant(), scope.user(), placed, offers).await?;
        let catalog = Catalog::for_report(client, scope)
            .await
            .map_err(|e| ReportError::Database(e.into()))?;
        Ok(reports
            .into_iter()
            .map(|report| {
                let access = if report.definition.oversight {
                    format!("{}:oversight:{}", report.version, jiff::Timestamp::now())
                } else {
                    access_key(&catalog, &report, &self.records)
                };
                (report, access)
            })
            .collect())
    }

    async fn name_references<'a>(
        &self,
        db: &mut Db,
        scope: &Scope,
        columns: &[Column],
        rows: impl Iterator<Item = &'a mut Vec<Value>>,
        group_keys: bool,
    ) -> Outcome<Vec<ReferenceName>> {
        let mut rows: Vec<_> = rows.collect();
        self.name_codes(db, scope, columns, &mut rows, group_keys)
            .await?;
        let mut names = Vec::new();
        let mut cells: std::collections::BTreeMap<&str, Vec<&mut Value>> = Default::default();
        for row in rows {
            for (column, value) in columns.iter().zip(row) {
                if let Some(kind) = column.reference.filter(|_| !value.is_null()) {
                    cells.entry(kind).or_default().push(value);
                }
            }
        }
        for (kind, values) in cells {
            let ids: std::collections::BTreeSet<String> = values.iter().map(|v| cell(v)).collect();
            let references: Vec<_> = ids
                .into_iter()
                .map(|id| bilibi_records::Reference::new(kind, id))
                .collect();
            let mut labels = std::collections::BTreeMap::new();
            for chunk in references.chunks(100) {
                for resolved in self.records.resolve(db, scope, chunk).await? {
                    names.push(ReferenceName {
                        kind: kind.to_owned(),
                        id: resolved.reference.id.clone(),
                        label: resolved.label.clone(),
                    });
                    labels.insert(
                        resolved.reference.id,
                        resolved.label.unwrap_or_else(|| "Restricted".into()),
                    );
                }
            }
            for value in values {
                let id = cell(value);
                let label = labels.get(&id).map(String::as_str).unwrap_or("Restricted");
                *value = if group_keys {
                    serde_json::json!({"stored_id": id, "label": label})
                } else {
                    Value::String(label.to_owned())
                };
            }
        }
        Ok(names)
    }

    /// Each cell of a column that holds pick-list codes shows their labels
    /// in the reader's language: one code, or several joined by `, `, as a
    /// list rollup draws them. A group key keeps its code for drilling in.
    async fn name_codes(
        &self,
        db: &mut Db,
        scope: &Scope,
        columns: &[Column],
        rows: &mut [&mut Vec<Value>],
        group_keys: bool,
    ) -> Outcome<()> {
        let mut lists: BTreeMap<&str, std::collections::HashMap<String, String>> = BTreeMap::new();
        for (i, column) in columns.iter().enumerate() {
            let Some(list) = picklist(column) else {
                continue;
            };
            if !lists.contains_key(list) {
                let client = db.get().await.map_err(Error::from)?;
                let labels = self.picklists.labels(&**client, scope, list).await?;
                lists.insert(list, labels);
            }
            let labels = &lists[list];
            for row in rows.iter_mut() {
                let Some(value) = row.get_mut(i) else {
                    continue;
                };
                let Value::String(codes) = &*value else {
                    continue;
                };
                let label = codes
                    .split(", ")
                    .map(|code| labels.get(code).map_or(code, String::as_str))
                    .collect::<Vec<_>>()
                    .join(", ");
                *value = if group_keys {
                    json!({"stored_id": codes, "label": label})
                } else {
                    Value::String(label)
                };
            }
        }
        Ok(())
    }

    async fn reference_names_current(
        &self,
        db: &mut Db,
        scope: &Scope,
        names: &[ReferenceName],
    ) -> Outcome<bool> {
        let mut kinds: BTreeMap<&str, Vec<&ReferenceName>> = BTreeMap::new();
        for name in names {
            kinds.entry(&name.kind).or_default().push(name);
        }
        for (kind, names) in kinds {
            for chunk in names.chunks(100) {
                let references: Vec<_> = chunk
                    .iter()
                    .map(|name| bilibi_records::Reference::new(kind, &name.id))
                    .collect();
                let current = self.records.resolve(db, scope, &references).await?;
                if current.len() != chunk.len()
                    || current
                        .iter()
                        .zip(chunk)
                        .any(|(now, before)| now.label != before.label)
                {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Each row's own page, through Base Records: a kind its owner registers
    /// for this table names the record only when the reader may open it.
    async fn record_pages(
        &self,
        db: &mut Db,
        scope: &Scope,
        table: &bilibi_grid::Table,
        rows: &[(Value, Vec<Value>)],
    ) -> Outcome<Vec<bilibi_records::Resolved>> {
        let Some(kind) = self.records.kinds().find(|k| k.table == table.id()) else {
            return Ok(Vec::new());
        };
        let references: Vec<_> = rows
            .iter()
            .map(|(key, _)| bilibi_records::Reference::new(kind.key, cell(key)))
            .collect();
        let mut pages = Vec::new();
        for chunk in references.chunks(100) {
            pages.extend(self.records.resolve(db, scope, chunk).await?);
        }
        Ok(pages)
    }

    /// Runs a report as the reader: their catalog, grants and time zone.
    /// Columns, groupings, measures and sorts the reader cannot see are left
    /// out and listed; a filter on one refuses the run, so it cannot be used
    /// to infer a hidden value. Needs `reports.view`.
    pub async fn run(&self, db: &mut Db, scope: &Scope, id: i64, input: &RunInput) -> Outcome<Run> {
        let report = self.get(db, scope, id).await?;
        self.run_report(db, scope, report, input).await
    }

    /// Runs a built-in report as the reader, like a stored one.
    pub async fn run_builtin(
        &self,
        db: &mut Db,
        scope: &Scope,
        key: &str,
        input: &RunInput,
    ) -> Outcome<Run> {
        let report = self.builtin(db, scope, key).await?;
        self.run_report(db, scope, report, input).await
    }

    /// The built-in reports the reader can run: those over a record type
    /// their catalog includes. Needs `reports.view`.
    pub async fn builtins(&self, db: &Db, scope: &Scope) -> Outcome<Vec<Report>> {
        let client = db.get().await.map_err(Error::from)?;
        self.builtins_on(&**client, scope).await
    }
    async fn builtins_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Outcome<Vec<Report>> {
        authorize(client, scope, VIEW).await?;
        let catalog = Catalog::for_report(client, scope)
            .await
            .map_err(|e| ReportError::Database(e.into()))?;
        Ok(self
            .builtins
            .iter()
            .filter(|b| catalog.table(b.record_type).is_some())
            .filter_map(|b| as_report(b))
            .collect())
    }

    /// One built-in report the reader can run.
    pub async fn builtin(&self, db: &Db, scope: &Scope, key: &str) -> Outcome<Report> {
        let client = db.get().await.map_err(Error::from)?;
        self.builtin_on(&**client, scope, key).await
    }

    async fn builtin_on(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
        key: &str,
    ) -> Outcome<Report> {
        self.builtins_on(client, scope)
            .await?
            .into_iter()
            .find(|r| r.builtin == Some(key))
            .ok_or(ReportError::NotFound)
    }
    /// Saves the reader's own copy of a built-in report. Needs `reports.author`.
    pub async fn copy_builtin(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        key: &str,
        name: Option<&str>,
    ) -> Outcome<i64> {
        let original = self.builtin_on(tx.sql(), scope, key).await?;
        self.create(tx, scope, &copy_of(&original, name)).await
    }

    async fn run_report(
        &self,
        db: &mut Db,
        scope: &Scope,
        report: Report,
        input: &RunInput,
    ) -> Outcome<Run> {
        self.run_report_for(db, scope, report, input, None).await
    }

    async fn run_report_for(
        &self,
        db: &mut Db,
        scope: &Scope,
        report: Report,
        input: &RunInput,
        file_cap: Option<usize>,
    ) -> Outcome<Run> {
        if report.definition.oversight {
            return self.run_oversight(db, scope, report, input).await;
        }
        let bounds = self.bounds(db, scope, input.background).await?;
        let client = db.get().await.map_err(Error::from)?;
        let timezone = self
            .display
            .display(&**client, scope, None, "en")
            .await?
            .timezone;
        let catalog = Catalog::for_report(&**client, scope)
            .await
            .map_err(|e| ReportError::Database(e.into()))?;
        let root = catalog
            .table(&report.record_type)
            .ok_or(ReportError::Unreadable)?;
        let resolve = |spec: &str| catalog.resolve(root, spec).ok();
        let mut left_out = Vec::new();
        let mut keep = |spec: &str| -> Option<Column> {
            let column = resolve(spec);
            if column.is_none() && !left_out.iter().any(|s| s == spec) {
                left_out.push(spec.to_owned());
            }
            column
        };
        let definition = &report.definition;
        let mut filters = Vec::new();
        let drill = input.drill.iter().map(|f| (f, None));
        let saved = definition
            .filters
            .iter()
            .enumerate()
            .map(|(i, f)| (f, input.answers.get(&i)));
        for (filter, answer) in saved.chain(drill) {
            let column = resolve(&filter.column)
                .ok_or_else(|| ReportError::HiddenFilter(filter.column.clone()))?;
            let typed = typed_filter(filter, answer, &column).map_err(|why| {
                ReportError::Invalid(field_errors(&format!("filter {}", filter.column), why))
            })?;
            filters.extend(typed);
        }
        let as_rows = report.kind == Kind::Rows || input.as_rows;
        if definition.min_count.is_some() {
            for grouping in &definition.groupings {
                if resolve(&grouping.column).is_none() {
                    return Err(ReportError::HiddenFilter(grouping.column.clone()));
                }
            }
            if let Some(col) = &definition.min_count_column {
                let resolved =
                    resolve(col).ok_or_else(|| ReportError::HiddenFilter(col.clone()))?;
                if catalog.mask(&resolved).is_some() {
                    return Err(ReportError::HiddenFilter(col.clone()));
                }
            }
            if as_rows
                && report.kind == Kind::Summary
                && input.drill.len() < definition.groupings.len()
            {
                return Err(ReportError::Invalid(field_errors(
                    "drill",
                    "drill into one group to list its records when a report has a minimum per group",
                )));
            }
        }
        let reference_names;
        let result = match report.kind {
            _ if as_rows => {
                let specs: Vec<String> = if report.kind == Kind::Rows {
                    definition.columns.clone()
                } else {
                    behind(root, definition)
                };
                // Each column once, as the projection draws it, so a totals
                // cell always sits under its own column (a definition saved
                // before duplicates were refused may still hold one).
                let mut once = std::collections::HashSet::new();
                let columns: Vec<Column> = specs
                    .iter()
                    .filter(|s| once.insert(s.as_str()))
                    .filter_map(|s| keep(s))
                    .collect();
                let sorts = if report.kind == Kind::Rows {
                    definition
                        .sorts()
                        .into_iter()
                        .filter(|s| keep(&s.column).is_some())
                        .collect()
                } else {
                    Vec::new()
                };
                let totals_of: Vec<Option<bilibi_grid::Measure>> =
                    if report.kind == Kind::Rows && definition.totals {
                        columns
                            .iter()
                            .map(|c| {
                                (c.reference.is_none() && c.ty.number() && c.spec != root.key())
                                    .then(|| bilibi_grid::Measure {
                                        column: c.spec.clone(),
                                        agg: bilibi_grid::Agg::Sum,
                                    })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                let measures: Vec<_> = totals_of.iter().flatten().cloned().collect();
                // A value saved before the setting's bound was 100 still runs.
                let page_size = self
                    .setting(&**client, scope, contributions::PAGE_SIZE_KEY)
                    .await?
                    .clamp(1, 100);
                db.release();
                let listing = listing::Listing {
                    record_type: report.record_type.clone(),
                    filters,
                    sorts,
                    specs: columns.iter().map(|c| c.spec.clone()).collect(),
                    bounds,
                    timezone: timezone.clone(),
                };
                let page = listing
                    .page(
                        db,
                        self,
                        scope,
                        input.page.saturating_mul(page_size),
                        page_size,
                        &measures,
                        file_cap,
                    )
                    .await?;
                reference_names = page.reference_names;
                let rows = page.rows;
                // A file holds no links: the reader opens records from the page.
                let pages = if file_cap.is_some() {
                    Vec::new()
                } else {
                    self.record_pages(db, scope, root, &rows).await?
                };
                let totals = if !measures.is_empty() {
                    let mut sums = page.totals.into_iter();
                    Some(
                        totals_of
                            .iter()
                            .map(|m| {
                                if m.is_some() {
                                    sums.next().unwrap_or(Value::Null)
                                } else {
                                    Value::Null
                                }
                            })
                            .collect(),
                    )
                } else {
                    None
                };
                RunResult::Rows {
                    columns: page.columns.iter().map(info).collect(),
                    rows,
                    pages,
                    total: page.total,
                    page: input.page,
                    page_size,
                    totals,
                }
            }
            Kind::Rows | Kind::Summary | Kind::Matrix => {
                let groupings: Vec<_> = definition
                    .groupings()
                    .into_iter()
                    .filter(|g| keep(&g.column).is_some())
                    .collect();
                let measures: Vec<_> = definition
                    .measures()
                    .into_iter()
                    .filter(|m| keep(&m.column).is_some())
                    .collect();
                let max_groups = self
                    .setting(&**client, scope, contributions::MAX_GROUPS_KEY)
                    .await?;
                db.release();
                let mut summary = bilibi_grid::report_summary(
                    db,
                    scope,
                    &report.record_type,
                    &SummarySpec {
                        bounds,
                        filters,
                        groupings,
                        measures,
                        min_count: definition.min_count(),
                        timezone: timezone.clone(),
                        max_groups,
                    },
                )
                .await
                .map_err(grid)?;
                let group_columns: Vec<_> =
                    summary.groupings.iter().map(|(c, _)| c.clone()).collect();
                reference_names = self
                    .name_references(
                        db,
                        scope,
                        &group_columns,
                        summary.lines.iter_mut().map(|l| &mut l.keys),
                        true,
                    )
                    .await?;
                let measure_columns: Vec<_> = summary
                    .measures
                    .iter()
                    .map(|(c, a)| match a {
                        bilibi_grid::Agg::Min | bilibi_grid::Agg::Max => c.clone(),
                        _ => Column {
                            agg: Some(*a),
                            ..c.clone()
                        },
                    })
                    .collect();
                let mut values: Vec<_> = summary
                    .lines
                    .iter_mut()
                    .map(|l| &mut l.values)
                    .chain([&mut summary.total.values])
                    .collect();
                self.name_codes(db, scope, &measure_columns, &mut values, false)
                    .await?;
                RunResult::Summary {
                    groupings: summary
                        .groupings
                        .iter()
                        .map(|(c, b)| (info(c), b.map(|b| b.key())))
                        .collect(),
                    measures: summary
                        .measures
                        .iter()
                        .map(|(c, a)| (info(c), a.key()))
                        .collect(),
                    lines: summary
                        .lines
                        .into_iter()
                        .map(|l| (l.keys, l.subtotal, l.rows, l.values))
                        .collect(),
                    total: (summary.total.rows, summary.total.values),
                    chart: definition.chart.clone(),
                }
            }
        };
        let run = Run {
            reference_names,
            report,
            oversight: Vec::new(),
            left_out,
            timezone,
            result,
        };
        Ok(run)
    }

    /// Saves a new report owned by the actor, inside the caller's audited
    /// transaction. Needs `reports.author`; the draft is checked first.
    pub async fn create(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &Draft,
    ) -> Outcome<i64> {
        bilibi_authz::authorize_key(tx.sql(), scope, AUTHOR)
            .await
            .map_err(denied)?;
        self.check_mutation_draft(tx, scope, draft).await?;
        let (tenant, owner) = (scope.tenant(), scope.user());
        let draft = draft.clone();
        Ok(tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let write = store::Write {
                        name: draft.name.trim(),
                        description: &draft.description,
                        record_type: &draft.record_type,
                        kind: draft.kind,
                        definition: &draft.definition,
                    };
                    let id = store::insert(sql, tenant, owner, &write).await?;
                    Ok((id, vec![change(id, json!({}), after(&draft))]))
                })
            })
            .await?)
    }

    /// Saves the actor's own copy of a report they can run, checked against
    /// their own catalog. Needs `reports.author`.
    pub async fn copy(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        name: Option<&str>,
    ) -> Outcome<i64> {
        let original = match store::read(tx.sql(), scope.tenant(), scope.user(), id, false).await {
            Err(Error::NotFound) => return Err(ReportError::NotFound),
            other => other?,
        };
        self.create(tx, scope, &copy_of(&original, name)).await
    }

    /// Replaces an own report's definition at `version`.
    pub async fn update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        draft: &Draft,
    ) -> Outcome<()> {
        let before = self.owned(tx, scope, id, version, AUTHOR).await?;
        self.check_mutation_draft(tx, scope, draft).await?;
        let (tenant, draft) = (scope.tenant(), draft.clone());
        let updated = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let write = store::Write {
                        name: draft.name.trim(),
                        description: &draft.description,
                        record_type: &draft.record_type,
                        kind: draft.kind,
                        definition: &draft.definition,
                    };
                    if !store::update(sql, tenant, id, version, &write).await? {
                        return Err(Error::Conflict);
                    }
                    Ok(((), vec![change(id, snapshot(&before), after(&draft))]))
                })
            })
            .await;
        updated.map_err(conflict)
    }

    /// Shares an own report's definition with everyone, chosen roles, or
    /// nobody, at `version`. Needs `reports.share`.
    pub async fn share(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        everyone: bool,
        roles: &[i64],
    ) -> Outcome<()> {
        let before = self.owned(tx, scope, id, version, SHARE).await?;
        if roles.len() > MAX_SHARE_ROLES {
            return Err(ReportError::Invalid(field_errors(
                "roles",
                "names at most 50 roles",
            )));
        }
        let mut roles = roles.to_vec();
        roles.sort_unstable();
        roles.dedup();
        let known = store::known_roles(tx.sql(), scope.tenant(), &roles).await?;
        if known != roles {
            return Err(ReportError::Invalid(field_errors(
                "roles",
                "names a role that does not exist",
            )));
        }
        let tenant = scope.tenant();
        let shared = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    if !store::share(sql, tenant, id, version, everyone, &roles).await? {
                        return Err(Error::Conflict);
                    }
                    let old = json!({"shared_with_everyone": before.shared_with_everyone, "roles": before.role_ids});
                    Ok(((), vec![change(id, old, json!({"shared_with_everyone": everyone, "roles": roles}))]))
                })
            })
            .await;
        shared.map_err(conflict)
    }

    /// Deletes an own report at `version`; its shares go with it.
    pub async fn delete(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Outcome<()> {
        let before = self.owned(tx, scope, id, version, AUTHOR).await?;
        let tenant = scope.tenant();
        let deleted = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    if !store::delete(sql, tenant, id, version).await? {
                        return Err(Error::Conflict);
                    }
                    Ok(((), vec![change(id, snapshot(&before), json!({}))]))
                })
            })
            .await;
        deleted.map_err(conflict)
    }

    /// The actor's own report at `version`, locked for a write, after the
    /// capability. A stale version is refused here, before the write, as the
    /// mutation boundary asks.
    async fn owned(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        capability: &str,
    ) -> Outcome<Report> {
        bilibi_authz::authorize_key(tx.sql(), scope, capability)
            .await
            .map_err(denied)?;
        let report = match store::read(tx.sql(), scope.tenant(), scope.user(), id, true).await {
            Err(Error::NotFound) => return Err(ReportError::NotFound),
            other => other?,
        };
        if !report.owned {
            return Err(ReportError::NotOwner);
        }
        if report.version != version {
            return Err(ReportError::Conflict);
        }
        Ok(report)
    }
}

/// Where a bound is read: the reader's current workplace, which falls back to
/// the installation's value. An account with no desk reads the tenant's chain,
/// as Tiling's shared layouts do.
fn settings_target(scope: &Scope) -> Target {
    match scope.current_company() {
        Some(organisation) => Target::Company(organisation),
        None => Target::Tenant,
    }
}

async fn authorize(
    client: &(impl tokio_postgres::GenericClient + Sync),
    scope: &Scope,
    key: &str,
) -> Outcome<()> {
    bilibi_authz::authorize_key(client, scope, key)
        .await
        .map_err(denied)
}
fn denied(error: Error) -> ReportError {
    match error {
        Error::Forbidden => ReportError::Forbidden,
        other => ReportError::Database(other),
    }
}
fn conflict(error: Error) -> ReportError {
    match error {
        Error::Conflict => ReportError::Conflict,
        other => ReportError::Database(other),
    }
}
fn change(id: i64, old: Value, new: Value) -> Change {
    Change {
        kind: KIND.into(),
        id,
        old,
        new,
    }
}
fn after(draft: &Draft) -> Value {
    json!({"name": draft.name.trim(), "description": draft.description, "record_type": draft.record_type, "kind": draft.kind.key(), "definition": draft.definition})
}
/// A built-in as the report a reader runs: never owned, never shared.
fn as_report(builtin: &'static Builtin) -> Option<Report> {
    Some(Report {
        id: 0,
        owner_id: 0,
        owned: false,
        name: builtin.name.to_owned(),
        description: builtin.description.to_owned(),
        record_type: builtin.record_type.to_owned(),
        kind: builtin.kind,
        definition: Definition::from_input(&(builtin.definition)()).ok()?,
        shared_with_everyone: false,
        role_ids: Vec::new(),
        version: 1,
        updated_at: String::new(),
        builtin: Some(builtin.key),
    })
}

/// A copy's draft: the given name, or "Copy of" the original's, kept to the
/// name bound.
fn copy_of(report: &Report, name: Option<&str>) -> Draft {
    let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => name.to_owned(),
        None => format!("Copy of {}", report.name)
            .chars()
            .take(120)
            .collect(),
    };
    Draft {
        name,
        description: report.description.clone(),
        record_type: report.record_type.clone(),
        kind: report.kind,
        definition: report.definition.clone(),
    }
}
fn snapshot(report: &Report) -> Value {
    json!({"name": report.name, "description": report.description, "record_type": report.record_type, "kind": report.kind.key(), "definition": report.definition, "version": report.version})
}
fn cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
/// One CSV record: every field quoted when it holds a comma, quote or line
/// break, and a leading `=`, `+`, `-` or `@` neutralised so a spreadsheet
/// never reads a value as a formula.
fn line(out: &mut String, fields: impl IntoIterator<Item = String>) {
    let fields: Vec<String> = fields
        .into_iter()
        .map(|field| {
            let field = if field.starts_with(['=', '+', '@'])
                || (field.starts_with('-') && field.parse::<f64>().is_err())
            {
                format!("'{field}")
            } else {
                field
            };
            if field.contains([',', '"', '\n', '\r']) {
                format!("\"{}\"", field.replace('"', "\"\""))
            } else {
                field
            }
        })
        .collect();
    out.push_str(&fields.join(","));
    out.push_str("\r\n");
}

inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/reports", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/module_registry", "base/database", "base/tenancy", "base/authz", "base/audit", "base/settings", "base/datetime", "base/grid", "base/agent_api", "base/ui", "base/menu", "base/locale", "base/dashboard", "base/artifacts", "base/queue", "base/notifications", "base/party_ids", "base/schedule", "base/mail", "base/templates", "base/records", "base/principal_directory", "base/labels", "base/picklists"],
        migrations: &MIGRATIONS,
        services: &[bilibi_module_registry::Service { id: SERVICE, factory: |services| {
            let reports = Arc::new(Reports {
                oversight: services.get(bilibi_grid::OVERSIGHT_QUERIES)?,
                settings: services.get("base/settings.store")?,
                display: services.get("base/datetime.display")?,
                records: services.get(bilibi_records::SERVICE)?,
                queue: services.get("base/queue.store")?,
                artifacts: services.get("base/artifacts.store")?,
                notifications: services.get("base/notifications.sink")?,
                authentication: services.get("base/tenancy.authentication")?,
                mutations: services.get("base/database.mutations")?,
                mailer: services.get("base/mail.mailer")?,
                templates: services.get(bilibi_templates::SERVICE)?,
                locales: services.get("base/locale.locales")?,
                directory: services.get("base/principal_directory.directory")?,
                labels: services.get(bilibi_labels::SERVICE)?,
                picklists: picklists(services.get(bilibi_picklists::SERVICE)?)?,
                origin: std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://localhost:3000".into()).trim_end_matches('/').to_owned(),
                builtins: builtin::validate(bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?.entries::<Builtin>(BUILTINS)?)?,
            });
            exports::bind_parties(services.get("base/tenancy.parties")?)?;
            agent_operations::bind(reports.clone())?;
            Ok(reports)
        }}, bilibi_module_registry::Service { id: web::SERVICE, factory: |services| {
            Ok(Arc::new(bilibi_ui::page::PageService::<Scope, Error>(Arc::new(web::Pages {
                reports: services.get(SERVICE)?,
                contracts: services.get(bilibi_agent_api::page::SERVICE)?,
                display: services.get("base/datetime.display")?,
                locales: services.get("base/locale.locales")?,
            }))))
        }}, bilibi_module_registry::Service { id: PREPARER, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(exports::Preparer(services.get(SERVICE)?)))))
        }}, bilibi_module_registry::Service { id: EXPORT_ENDED, factory: |services| {
            Ok(Arc::new(bilibi_queue::EndingService(Arc::new(exports::ExportEnded(services.get(SERVICE)?)))))
        }}, bilibi_module_registry::Service { id: SWEEPER, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(schedules::Sweeper { reports: services.get(SERVICE)?, schedule: services.get("base/schedule.store")? }))))
        }}, bilibi_module_registry::Service { id: DELIVERER, factory: |services| {
            Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(schedules::Deliverer(services.get(SERVICE)?)))))
        }}, bilibi_module_registry::Service { id: EXPORTED, factory: |services| {
            Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, Error>(Arc::new(web::download::Prepared {
                reports: services.get(SERVICE)?,
            }))))
        }}, bilibi_module_registry::Service { id: DOWNLOAD, factory: |services| {
            Ok(Arc::new(bilibi_ui::download::DownloadService::<Scope, Error>(Arc::new(web::download::Csv {
                reports: services.get(SERVICE)?,
            }))))
        }}],
    }
}

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, "base/reports.index", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
    method: bilibi_module_registry::contributions::Method::Get, path: web::INDEX, service: web::SERVICE, operation: "index",
    access: bilibi_module_registry::contributions::Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, "base/reports.show", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
    method: bilibi_module_registry::contributions::Method::Get, path: web::SHOW, service: web::SERVICE, operation: "show",
    access: bilibi_module_registry::contributions::Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::DOWNLOADS, "base/reports.export", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::Download {
    path: web::EXPORT_PATH, service: DOWNLOAD, operation: "csv",
    access: bilibi_module_registry::contributions::Access::Capability(EXPORT),
}) }
// Every page write is an operation contract (ADR 01).
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES, web::SERVICE, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::PageWrites {
    service: web::SERVICE,
    contracts: &[("create", "base.reports.create"), ("save_definition", "base.reports.update"), ("copy", "base.reports.copy"), ("save_sharing", "base.reports.share"), ("delete", "base.reports.delete"), ("prepare_export", "base.reports.prepare_export"), ("subscribe", "base.reports.subscribe"), ("pause_schedule", "base.reports.pause_subscription"), ("unsubscribe", "base.reports.unsubscribe")],
    pending: bilibi_module_registry::contributions::Pending::None,
}) }
bilibi_menu::contribute!(
    "base/reports",
    bilibi_menu::MenuItem::page("reports", "Reports", web::INDEX)
        .under("core")
        .company_scoped()
        .icon("chart-bar")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(800)
);

// A report the reader may run can be placed on their dashboard.
bilibi_dashboard::provide!(
    "base/reports",
    bilibi_dashboard::Provider {
        prefix: web::panel::PREFIX,
        embed: "base/reports.dashboard",
        placement: bilibi_dashboard::Placement::Grid,
        capability: Some(VIEW),
        refresh_interval: 60_000,
        entries: web::panel::entries,
    }
);
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::EMBEDS, "base/reports.dashboard", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::Embed {
    slot: "dashboard.reports", context: bilibi_module_registry::contributions::EmbedContext::Dashboard,
    service: web::SERVICE, operation: "panel", access: bilibi_module_registry::contributions::Access::Capability(VIEW),
}) }

inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::WORKERS, exports::WORKER, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::Worker { max_attempts: 5, validate: exports::validate }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::HANDLERS, exports::WORKER, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::HandlerBinding { service: PREPARER, capability: EXPORT }) }
// A prepared export downloads from its own path, for its requester only.
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::DOWNLOADS, "base/reports.exported", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::Download {
    path: "/report-exports/{id}", service: EXPORTED, operation: "file",
    access: bilibi_module_registry::contributions::Access::Capability(EXPORT),
}) }

// Scheduled deliveries: Schedule's recurrence sweeps due subscriptions as the
// `scheduler` principal; each delivery then runs as its recipient. Like every
// contributed recurrence it runs nothing until an operator enables it.
// An export job that ends without finishing fails its export (queue README, "When a job ends without finishing").
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::ENDINGS, exports::WORKER, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::EndingBinding { service: EXPORT_ENDED, principal: exports::MONITOR, capability: contributions::EXPORT_FAIL }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::WORKERS, schedules::SWEEP, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::Worker { max_attempts: 5, validate: schedules::validate_sweep }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::HANDLERS, schedules::SWEEP, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::HandlerBinding { service: SWEEPER, capability: bilibi_schedule::EXECUTE }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_schedule::DEFINITIONS, "base/reports.deliveries", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_schedule::Definition {
    name: "Deliver scheduled reports", expression: "*/15 * * * *", timezone: "Etc/UTC",
    task_name: "Base Reports scheduled deliveries", worker: schedules::SWEEP, args: || json!({}),
    overlap: bilibi_schedule::Overlap::Forbid, misfire: bilibi_schedule::Misfire::Coalesce, reach: bilibi_schedule::Reach::Installation, owner_route: Some(web::INDEX),
}) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::WORKERS, schedules::DELIVER, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::Worker { max_attempts: 5, validate: schedules::validate_delivery }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_queue::HANDLERS, schedules::DELIVER, bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_queue::HandlerBinding { service: DELIVERER, capability: EXPORT }) }
inventory::submit! { bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES, "base/reports.builtin", bilibi_module_registry::Provenance { module: "base/reports", source: file!(), line: line!() }, &bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Company,
    method: bilibi_module_registry::contributions::Method::Get, path: web::BUILTIN, service: web::SERVICE, operation: "builtin",
    access: bilibi_module_registry::contributions::Access::Capability(VIEW), framed: true,
}) }
