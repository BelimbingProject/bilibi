//! A report's whole result as a file, run as the reader: the table every
//! format shares (every page of a list with its totals line, the lines of a
//! summary, or a matrix laid out down and across), then CSV or a text PDF
//! (`bilibi_artifacts::pdf`). Each export is audited with the report, the
//! reader, the format and the row count, never the data.
use crate::{
    contributions, line,
    web::{figures, result},
    Kind, Report, ReportError, Reports, RunInput, RunResult, EXPORT,
};
use bilibi_artifacts::pdf;
use bilibi_audit::{record_action, Attribution};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};

type Outcome<T> = Result<T, ReportError>;

/// Columns a PDF table holds (`pdf::render`).
const PDF_COLUMNS: usize = 20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Csv,
    Pdf,
}
impl Format {
    pub fn key(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Pdf => "pdf",
        }
    }
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "csv" => Some(Self::Csv),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv",
            Self::Pdf => "application/pdf",
        }
    }
}

/// A finished export.
#[derive(Debug)]
pub struct File {
    pub(crate) reference_names: Vec<crate::ReferenceName>,
    pub filename: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
    /// Result lines in the file (rows, summary lines or matrix rows).
    pub rows: usize,
    /// No record matched. Kept apart from `rows`: an ungrouped summary
    /// is one line however many records it counts.
    pub empty: bool,
}

/// The result laid out as one table, whatever the format.
pub(crate) struct Tabled {
    reference_names: Vec<crate::ReferenceName>,
    pub name: String,
    pub description: String,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Result lines, totals lines not counted.
    pub records: usize,
    /// No record matched.
    pub empty: bool,
}

impl Reports {
    /// The whole result as a file, within the interactive export cap.
    /// Needs `reports.export`.
    pub async fn export(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        input: &RunInput,
        format: Format,
    ) -> Outcome<File> {
        let cap = self.export_rows(db, scope).await?;
        self.export_within(
            db,
            scope,
            self.get(db, scope, id).await?,
            input,
            format,
            cap,
            false,
        )
        .await
    }

    /// The whole result of a built-in report as a file, within the interactive
    /// export cap. Needs `reports.export`.
    pub async fn export_builtin(
        &self,
        db: &mut Db,
        scope: &Scope,
        key: &str,
        input: &RunInput,
        format: Format,
    ) -> Outcome<File> {
        let cap = self.export_rows(db, scope).await?;
        self.export_within(
            db,
            scope,
            self.builtin(db, scope, key).await?,
            input,
            format,
            cap,
            false,
        )
        .await
    }

    /// Whether the file can be made for this reader now, without making
    /// or auditing it. The page asks before sending the browser to a PDF, so
    /// a refusal (too many rows or columns, text a PDF cannot print) reaches
    /// the reader in words, with the CSV beside it, not as a bare 403.
    pub async fn exportable(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        input: &RunInput,
        format: Format,
    ) -> Outcome<()> {
        let report = self.get(db, scope, id).await?;
        self.exportable_report(db, scope, report, input, format)
            .await
    }

    /// Like [`Reports::exportable`], for a built-in report.
    pub async fn exportable_builtin(
        &self,
        db: &mut Db,
        scope: &Scope,
        key: &str,
        input: &RunInput,
        format: Format,
    ) -> Outcome<()> {
        let report = self.builtin(db, scope, key).await?;
        self.exportable_report(db, scope, report, input, format)
            .await
    }

    async fn exportable_report(
        &self,
        db: &mut Db,
        scope: &Scope,
        report: Report,
        input: &RunInput,
        format: Format,
    ) -> Outcome<()> {
        {
            let client = db.get().await.map_err(Error::from)?;
            crate::authorize(&**client, scope, EXPORT).await?;
        }
        let cap = self.export_rows(db, scope).await?;
        let table = self.tabulate(db, scope, report, input, cap, false).await?;
        match format {
            Format::Csv => Ok(()),
            Format::Pdf => pdf::check_layout(&pdf_document(table)?).map_err(pdf_error),
        }
    }

    /// The same file within `cap` rows; the queued export and a scheduled
    /// delivery pass their own, and run under the `background` bounds. A delivered file is an export too, so its
    /// recipient needs `reports.export` like anyone downloading one.
    pub(crate) async fn export_within(
        &self,
        db: &mut Db,
        scope: &Scope,
        report: Report,
        input: &RunInput,
        format: Format,
        cap: usize,
        background: bool,
    ) -> Outcome<File> {
        {
            let client = db.get().await.map_err(Error::from)?;
            crate::authorize(&**client, scope, EXPORT).await?;
        }
        let (id, builtin) = (report.id, report.builtin);
        let mut table = self
            .tabulate(db, scope, report, input, cap, background)
            .await?;
        let filename = format!("{}.{}", slug(&table.name), format.key());
        let (rows, empty) = (table.records, table.empty);
        let mut reference_names = std::mem::take(&mut table.reference_names);
        let bytes = render(table, format)?;
        let client = db.get().await.map_err(Error::from)?;
        let mut details = json!({"semantic": true, "source": "Reports", "summary": format!("Report exported as {}", format.key().to_uppercase()), "report_id": id, "rows": rows, "format": format.key()});
        if let Some(key) = builtin {
            details["builtin"] = json!(key);
        }
        record_action(
            &**client,
            &Attribution::from_scope(scope),
            None,
            "base.reports.exported",
            details,
            true,
        )
        .await?;
        reference_names.sort();
        reference_names.dedup();
        Ok(File {
            reference_names,
            filename,
            content_type: format.content_type(),
            bytes,
            rows,
            empty,
        })
    }

    /// Runs the report as the reader and lays every line out, within `cap`.
    pub(crate) async fn tabulate(
        &self,
        db: &mut Db,
        scope: &Scope,
        report: Report,
        input: &RunInput,
        cap: usize,
        background: bool,
    ) -> Outcome<Tabled> {
        // The page's answers, drill-downs and records view; every page.
        let mut input = RunInput {
            page: 0,
            background,
            ..input.clone()
        };
        let first = self
            .run_report_for(db, scope, report.clone(), &input, Some(cap))
            .await?;
        let oversight = first.report.definition.oversight;
        let status = first.oversight_status();
        let cohort = first.oversight.clone();
        let (name, description, kind) = (
            first.report.name.clone(),
            first.report.description.clone(),
            first.report.kind,
        );
        let mut table = Tabled {
            reference_names: first.reference_names.clone(),
            name,
            description,
            headers: Vec::new(),
            rows: Vec::new(),
            records: 0,
            empty: false,
        };
        match &first.result {
            RunResult::Rows {
                columns,
                total,
                page_size,
                totals,
                ..
            } => {
                if *total as usize > cap {
                    let prepared = if !background && report.can_prepare(&input) {
                        Some(self.queued_rows(db, scope).await?)
                    } else {
                        None
                    };
                    let author = report.owned
                        && bilibi_authz::holds(
                            &**db.get().await.map_err(Error::from)?,
                            scope,
                            crate::AUTHOR,
                        )
                        .await?;
                    return Err(ReportError::Refused(
                        report.export_hint(*total, cap, prepared, author),
                    ));
                }
                table.empty = *total == 0;
                table.headers = columns.iter().map(|c| c.label.clone()).collect();
                let types: Vec<_> = columns.iter().map(|c| c.ty).collect();
                let totals = totals.clone();
                let expected_total = *total;
                let first_page = (*page_size).max(1);
                let mut current = Some(first);
                if !oversight {
                    if let Some(RunResult::Rows { rows, .. }) = current.take().map(|r| r.result) {
                        push_rows(&mut table, rows, &types);
                    }
                } else {
                    let pages = (expected_total as usize).div_ceil(first_page);
                    for page in 0..pages {
                        let run = match current.take() {
                            Some(run) => run,
                            None => {
                                input.page = page;
                                self.run_report(db, scope, report.clone(), &input).await?
                            }
                        };
                        if oversight
                            && (run.oversight != cohort
                                || !matches!(&run.result,RunResult::Rows{ total:now,.. } if *now==expected_total))
                        {
                            return Err(ReportError::Refused("Oversight access or record counts changed during download. Refresh and download again.".into()));
                        }
                        table.reference_names.extend(run.reference_names);
                        if let RunResult::Rows { rows, .. } = run.result {
                            push_rows(&mut table, rows, &types);
                        }
                    }
                }
                if let Some(totals) = totals {
                    let label = totals.iter().position(Value::is_null);
                    if label.is_none() {
                        // Keep numeric cells numeric even for an all-number
                        // report: an explicit label column carries the total.
                        table.headers.insert(0, "Row".into());
                        for row in &mut table.rows {
                            row.insert(0, String::new());
                        }
                    }
                    let mut last: Vec<String> = totals
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            if Some(i) == label {
                                "Total".into()
                            } else {
                                figures::plain(v, types.get(i).copied().unwrap_or(""), None)
                            }
                        })
                        .collect();
                    if label.is_none() {
                        last.insert(0, "Total".into());
                    }
                    table.rows.push(last);
                }
            }
            RunResult::Summary {
                groupings,
                measures,
                lines,
                total,
                ..
            } if kind == Kind::Matrix && groupings.len() == 2 && !oversight => {
                // The page's own layout, column totals included.
                let pivot = result::pivot(measures, lines, total);
                table.headers = std::iter::once(groupings[0].0.label.clone())
                    .chain(pivot.across.iter().map(|v| {
                        let text = result::key_text(v, groupings[1].1);
                        if text.is_empty() {
                            "(none)".into()
                        } else {
                            text
                        }
                    }))
                    .chain(std::iter::once("Total".to_owned()))
                    .collect();
                let text = |v: &Option<Value>| pivot.plain(v.as_ref());
                for (r, d) in pivot.down.iter().enumerate() {
                    let mut row = vec![result::key_text(d, groupings[0].1)];
                    row.extend(pivot.cells[r].iter().map(text));
                    row.push(text(&pivot.row_totals[r]));
                    table.rows.push(row);
                    table.records += 1;
                }
                let mut last = vec!["Total".to_owned()];
                last.extend(pivot.column_totals.iter().map(text));
                last.push(pivot.plain(Some(&pivot.grand)));
                table.rows.push(last);
                table.empty = total.0 == 0;
            }
            RunResult::Summary {
                groupings,
                measures,
                lines,
                total,
                ..
            } => {
                table.headers = groupings
                    .iter()
                    .map(|(c, _)| c.label.clone())
                    .chain(std::iter::once("Records".to_owned()))
                    .chain(
                        measures
                            .iter()
                            .map(|(c, agg)| format!("{} ({})", c.label, result::agg_label(agg))),
                    )
                    .collect();
                let figures = |values: &[Value]| -> Vec<String> {
                    let columns = values.iter().zip(measures);
                    columns
                        .map(|(v, (c, agg))| figures::plain(v, c.ty, Some(agg)))
                        .collect()
                };
                for (keys, subtotal, count, values) in lines {
                    let mut fields: Vec<String> = keys
                        .iter()
                        .zip(groupings)
                        .map(|(k, (_, bucket))| result::key_text(k, *bucket))
                        .collect();
                    if *subtotal {
                        if let Some(last) = fields.last_mut() {
                            *last = "Subtotal".into();
                        }
                    }
                    fields.push(count.to_string());
                    fields.extend(figures(values));
                    table.rows.push(fields);
                    table.records += 1;
                }
                let mut last: Vec<String> = Vec::new();
                if groupings.is_empty() {
                    // Ungrouped, the total is the whole result.
                    table.records += 1;
                } else {
                    last.push("Total".into());
                    last.extend(std::iter::repeat_n(String::new(), groupings.len() - 1));
                }
                last.push(total.0.to_string());
                last.extend(figures(&total.1));
                table.rows.push(last);
                table.empty = total.0 == 0;
            }
        }
        if let Some(status) = status {
            table.headers.push("Oversight status".into());
            for row in &mut table.rows {
                row.push(status.clone());
            }
            if table.rows.is_empty() {
                let mut row = vec![String::new(); table.headers.len() - 1];
                row.push(status);
                table.rows.push(row);
            }
        }
        Ok(table)
    }

    /// The most rows a queued export holds, for the reader's company.
    pub(crate) async fn queued_rows(&self, db: &Db, scope: &Scope) -> Outcome<usize> {
        let client = db.get().await.map_err(Error::from)?;
        Ok(self
            .setting(&**client, scope, contributions::QUEUED_ROWS_KEY)
            .await?)
    }
}

fn push_rows(table: &mut Tabled, rows: Vec<(Value, Vec<Value>)>, types: &[&str]) {
    for (_, cells) in rows {
        let row = cells.iter().enumerate();
        table.rows.push(
            row.map(|(i, v)| figures::plain(v, types.get(i).copied().unwrap_or(""), None))
                .collect(),
        );
        table.records += 1;
    }
}

impl Report {
    // Prepared files repeat the report answers, but cannot repeat a drill-down.
    pub(crate) fn can_prepare(&self, input: &RunInput) -> bool {
        self.builtin.is_none()
            && !self.definition.oversight
            && !input.as_rows
            && input.drill.is_empty()
    }

    pub(crate) fn export_hint(
        &self,
        total: i64,
        limit: usize,
        prepared: Option<usize>,
        author: bool,
    ) -> String {
        if prepared.is_some_and(|limit| total as usize <= limit) {
            return format!("For all {total} rows, choose Prepare CSV.");
        }
        if self.definition.filters.iter().any(|filter| filter.ask) {
            format!("Use Ask when run to narrow {total} rows to {limit} or fewer.")
        } else if author {
            format!("Filter these {total} rows to {limit} or fewer in Definition.")
        } else {
            format!("Ask the report author to narrow {total} rows to {limit} or fewer.")
        }
    }
}

/// The table in `format`. A PDF holds 20 columns and Latin-1 text; anything
/// else is refused in words rather than altered.
fn render(table: Tabled, format: Format) -> Outcome<Vec<u8>> {
    match format {
        Format::Csv => {
            let mut out = String::new();
            line(&mut out, table.headers);
            for row in table.rows {
                line(&mut out, row);
            }
            Ok(out.into_bytes())
        }
        Format::Pdf => pdf::render(&pdf_document(table)?).map_err(pdf_error),
    }
}

fn pdf_document(table: Tabled) -> Outcome<pdf::Document> {
    use pdf::{Block, Document, Metadata};
    if table.headers.len() > PDF_COLUMNS {
        return Err(ReportError::Refused(format!(
            "A PDF holds at most {PDF_COLUMNS} columns; this result has {}. Download it as CSV instead.",
            table.headers.len()
        )));
    }
    let mut blocks = Vec::new();
    if !table.description.is_empty() {
        blocks.push(Block::Text(table.description));
    }
    // Column labels are Grid's own words, whose link mark `›` the
    // PDF's Latin-1 font lacks; the data itself is never altered.
    blocks.push(Block::Table {
        headers: table.headers.iter().map(|h| h.replace('›', ">")).collect(),
        rows: table.rows,
    });
    Ok(Document {
        title: table.name,
        metadata: Metadata {
            subject: Some("Report".into()),
            ..Metadata::default()
        },
        blocks,
    })
}

fn pdf_error(error: bilibi_artifacts::Error) -> ReportError {
    match error {
        bilibi_artifacts::Error::UnsupportedText => ReportError::Refused(
            "This result holds characters a PDF here cannot print. Download it as CSV instead."
                .into(),
        ),
        _ => ReportError::Refused("The PDF could not be made. Download it as CSV instead.".into()),
    }
}

/// A file name from the report's name: lower-case words joined by `-`.
pub(crate) fn slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "report".into()
    } else {
        slug
    }
}
