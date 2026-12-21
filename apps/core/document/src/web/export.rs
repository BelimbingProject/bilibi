//! Downloads for `core/document`: revision file downloads and previews, plus
//! the human-readable metadata CSV export (`/documents/export.csv`).
use super::{filter_of, Clock};
use crate::{
    Document, Documents, Filter, ScanStatus, Sort, Source, LIST_CATEGORY, LIST_STATUS,
    LIST_SUB_CATEGORY, LIST_TYPE,
};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::Services;
use bilibi_picklists::PickLists;
use bilibi_tenancy::Scope;
use bilibi_ui::download::{Download, DownloadFuture, DownloadRequest, FileBody};
use jiff::Timestamp;
use std::{collections::HashMap, sync::Arc};

/// The most rows one CSV export writes. A longer list ends with a line that
/// says so and is saved under a name that says so.
const EXPORT_ROWS: usize = 5_000;
/// The rows the export asks `Documents::list` for at a time: the largest
/// page it returns.
const EXPORT_PAGE: i64 = 300;

/// A CSV cell: quoted when needed, and a leading `=`, `+`, `-`, `@`, tab or
/// carriage return made inert so a spreadsheet never runs it.
fn csv_cell(value: &str) -> String {
    let value = if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value
    }
}
fn csv_row(cells: &[String]) -> String {
    let mut line = cells
        .iter()
        .map(|c| csv_cell(c))
        .collect::<Vec<_>>()
        .join(",");
    line.push_str("\r\n");
    line
}

/// The downloads: a revision's file (`/documents/{id}/revisions/{revision}/file`)
/// read through `base/artifacts` every time, the same file shown in place when
/// its type is one a browser shows safely (`.../preview`, the same read and
/// the same authority, not a second path to the bytes), and the list's
/// metadata as CSV (`/documents/export.csv`), never a file's content.
pub struct Files {
    documents: Arc<Documents>,
    picklists: Arc<PickLists>,
    display: Arc<bilibi_datetime::DisplayPolicy>,
    locales: Arc<bilibi_locale::Locales>,
}
impl Files {
    pub fn new(s: &Services) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            documents: s.get(crate::SERVICE)?,
            picklists: s.get(bilibi_picklists::SERVICE)?,
            display: s.get("base/datetime.display")?,
            locales: s.get("base/locale.locales")?,
        })
    }
    async fn export(
        &self,
        db: &Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<FileBody> {
        // `list` returns one bounded page, so the export reads page after
        // page until it holds every match or `EXPORT_ROWS` of them.
        let mut entries: Vec<Document> = Vec::new();
        let mut latest: HashMap<i64, crate::Revision> = HashMap::new();
        let mut due: HashMap<i64, std::time::SystemTime> = HashMap::new();
        let mut seen = std::collections::HashSet::new();
        let mut total = 0;
        for number in 1.. {
            let filter = Filter {
                sort: Sort::Name,
                descending: false,
                page: number,
                page_size: EXPORT_PAGE,
                ..filter_of(query)
            };
            let mut page = self.documents.list(db, scope, &filter).await?;
            total = usize::try_from(page.total).unwrap_or(0);
            if page.entries.is_empty() {
                break;
            }
            // A document filed between two reads can shift a row onto the
            // next page: keep its first appearance only.
            page.entries.retain(|d| seen.insert(d.id));
            page.entries
                .truncate(EXPORT_ROWS.saturating_sub(entries.len()));
            latest.extend(
                self.documents
                    .latest_revisions(db, scope, &page.entries)
                    .await?,
            );
            due.extend(page.retention_due_at);
            entries.extend(page.entries);
            if entries.len() >= EXPORT_ROWS.min(total) {
                break;
            }
        }
        let words = {
            let client = db.get().await?;
            bilibi_grid::RecordWords::load(&**client, scope, "documents").await?
        };
        let mut csv = csv_row(
            &[
                words.field("id", "ID"),
                words.field("name", "Name"),
                words.field("publish_date", "Published"),
                words.field("source", "Source"),
                words.field("external_url", "Link"),
                words.field("category", "Category"),
                words.field("sub_category", "Sub-category"),
                words.field("document_type", "Type"),
                words.field("status", "Status"),
                words.field("sync_id", "Integration sync ID"),
                words.field("related_document_id", "Related document ID"),
                words.field("related_revision_id", "Related revision ID"),
                words.field("relation", "Relation"),
                words.field("revision", "Revision"),
                "Latest scan status",
                words.field("last_revision_at", "Last revision"),
                "Retention ended",
                "Filing company",
                words.field("created_at", "Created"),
            ]
            .map(String::from),
        );
        if !entries.is_empty() {
            let format = {
                let client = db.get().await?;
                let locale = self.locales.resolve(&**client, scope, None).await?.locale;
                let clock = Clock(self.display.display(&**client, scope, None, locale).await?)
                    .with_browser_zone(query.get("tz").map(String::as_str));
                let categories = self
                    .picklists
                    .labels(&**client, scope, LIST_CATEGORY)
                    .await?;
                let sub_categories = self
                    .picklists
                    .labels(&**client, scope, LIST_SUB_CATEGORY)
                    .await?;
                let types = self.picklists.labels(&**client, scope, LIST_TYPE).await?;
                let statuses = self.picklists.labels(&**client, scope, LIST_STATUS).await?;
                let companies = self.documents.company_names(db, scope, &entries).await?;
                ExportFormat {
                    clock,
                    categories,
                    sub_categories,
                    types,
                    statuses,
                    companies,
                }
            };
            for d in &entries {
                csv.push_str(&csv_row(&row(
                    d,
                    &format,
                    latest.get(&d.id),
                    due.get(&d.id),
                )));
            }
        }
        let partial = total > entries.len();
        self.documents
            .exported(db, scope, &filter_of(query), entries.len(), total)
            .await?;
        if partial {
            csv.push_str(&csv_row(&[format!(
                "Not complete: the first {} of {total} documents. Narrow the filters and export again for the rest.",
                entries.len()
            )]));
        }
        Ok(FileBody::attachment(
            csv.into_bytes(),
            "text/csv",
            if partial {
                "documents-not-complete.csv"
            } else {
                "documents.csv"
            },
        ))
    }
}
struct ExportFormat {
    clock: Clock,
    categories: HashMap<String, String>,
    sub_categories: HashMap<String, String>,
    types: HashMap<String, String>,
    statuses: HashMap<String, String>,
    companies: HashMap<i64, String>,
}
fn picklist_label(labels: &HashMap<String, String>, code: Option<&str>) -> String {
    match code {
        None => String::new(),
        Some(code) => labels.get(code).cloned().unwrap_or_else(|| code.to_owned()),
    }
}
fn source_label(source: Source) -> &'static str {
    match source {
        Source::Internal => "File",
        Source::External => "Link",
    }
}
fn relation_label(relation: Option<&str>) -> String {
    match relation {
        Some("supersedes") => "Supersedes".into(),
        Some("replaces") => "Replaces".into(),
        Some(other) => other.to_owned(),
        None => String::new(),
    }
}
fn scan_status_label(status: ScanStatus) -> &'static str {
    match status {
        ScanStatus::NotScanned => "Not scanned",
        ScanStatus::Pending => "Scan pending",
        ScanStatus::Clean => "Clean",
        ScanStatus::Quarantined => "Quarantined",
        ScanStatus::Failed => "Scan failed",
        ScanStatus::Unscanned => "Scanner unavailable",
    }
}
fn row(
    d: &Document,
    format: &ExportFormat,
    latest: Option<&crate::Revision>,
    due: Option<&std::time::SystemTime>,
) -> Vec<String> {
    vec![
        d.id.to_string(),
        d.name.clone(),
        format.clock.date(d.publish_date),
        source_label(d.source).into(),
        d.external_url.clone().unwrap_or_default(),
        picklist_label(&format.categories, d.category.as_deref()),
        picklist_label(&format.sub_categories, d.sub_category.as_deref()),
        picklist_label(&format.types, d.document_type.as_deref()),
        picklist_label(&format.statuses, Some(&d.status)),
        d.sync_id.clone().unwrap_or_default(),
        d.related_document_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        d.related_revision_id
            .map(|id| id.to_string())
            .unwrap_or_default(),
        relation_label(d.relation.as_deref()),
        d.revision.to_string(),
        latest
            .map(|r| scan_status_label(r.scan_status).to_owned())
            .unwrap_or_default(),
        format.clock.timestamp(d.last_revision_at),
        due.and_then(|at| Timestamp::try_from(*at).ok())
            .map(|at| format.clock.timestamp(at))
            .unwrap_or_default(),
        format
            .companies
            .get(&d.company_id)
            .cloned()
            .unwrap_or_default(),
        format.clock.timestamp(d.created_at),
    ]
}
impl Download<Scope, Error> for Files {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            if request.operation == "export" {
                return self.export(request.db, request.scope, request.query).await;
            }
            let number = |key: &str| {
                request
                    .path
                    .get(key)
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|v| *v > 0)
                    .ok_or(Error::NotFound)
            };
            let id = number("id")?;
            let revision = i32::try_from(number("revision")?).map_err(|_| Error::NotFound)?;
            match self
                .documents
                .read_file(request.db, request.scope, id, revision)
                .await
            {
                Ok(file) if request.operation == "preview" => {
                    FileBody::preview(file.bytes, &file.content_type, &file.file_name)
                        .ok_or(Error::NotFound)
                }
                Ok(file) => Ok(FileBody::attachment(
                    file.bytes,
                    &file.content_type,
                    &file.file_name,
                )),
                Err(crate::WriteError::Access(error)) => Err(error),
                Err(crate::WriteError::Forbidden | crate::WriteError::Quarantined) => {
                    Err(Error::Forbidden)
                }
                Err(_) => Err(Error::NotFound),
            }
        })
    }
}
