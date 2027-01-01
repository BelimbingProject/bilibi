//! `/reports/{id}`: one report, read first. Result runs it as the reader
//! (ask-when-run answers and drill-downs narrow it; columns the reader
//! cannot see are named as left out); Definition is the editor, live for
//! its author and read-only for others; Sharing is the author's. Copy and
//! Delete confirm through the shared dialog. Answers and the page travel in
//! the address, so a link and the CSV download repeat the same question.
use super::{
    builder::Builder, clear_flash, flash_map, index::kind_label, page_error, refusal, render,
    report_path, result, schedule, Can, Pages, Refusal,
};
use crate::{ColumnInfo, FilterDef, Kind, Report, ReportError, RunInput, RunResult};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    params, ActionLink, Alert, BackLink, Badge, BadgeKind, Button, ButtonVariant, Card,
    ColumnsOutcome, ConfirmDialog, ConfirmPhrase, Fact, Facts, Field, FlashMap, Header, Html,
    IconButton, IconKind, InputKind, ListColumns, MultiSelect, StatusKind, Tab, Tabs,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

bilibi_table_columns::table_columns! { "base/reports",
    static EXPORTS = bilibi_table_columns::TableColumns::new("base_report_exports")
        .labels(&[("access", "Permission used"), ("expires_at", "File kept until")])
        .references(&[("company_id", "companies"), ("requester_id", "users")])
        .shown(&[
            ("created_at", "asked"),
            ("filename", "file"),
            ("message", "file"),
        ])
        .exclude(&[
            ("artifact_id", "Where the server keeps the file"),
            ("report_id", "Every row is of the report this page shows"),
        ]);
    static SCHEDULES = bilibi_table_columns::TableColumns::new("base_report_subscriptions")
        .labels(&[("include_owner", "Sent to owner"), ("last_run_at", "Last run")])
        .references(&[("company_id", "companies"), ("owner_id", "users")])
        .shown(&[
            ("frequency", "when"),
            ("at_minute", "when"),
            ("weekday", "when"),
            ("monthday", "when"),
            ("timezone", "when"),
            ("next_run_at", "next"),
        ])
        .exclude(&[("report_id", "Every row is of the report this page shows")]);
}

const TABS: [(&str, &str); 4] = [
    ("result", "Result"),
    ("definition", "Definition"),
    ("schedule", "Schedule"),
    ("sharing", "Sharing"),
];
const STALE_DRAFT: &str = "Someone saved this report while you were editing it, so your changes were not saved. They are still in the form; Discard changes loads the saved report.";
const STALE_SHARING: &str = "Someone saved this report while you were changing who it is shared with, so your sharing was not saved. Your choices are still in the form; Discard changes loads the saved sharing.";

/// Who the Sharing form shares with, at the version it was opened at, so a
/// save from an older form is refused as a conflict, never applied over a
/// newer one.
#[derive(Clone)]
struct Sharing {
    version: i64,
    everyone: bool,
    roles: Vec<i64>,
    /// Refused as stale: the reader's choices, kept until saved or discarded.
    dirty: bool,
}

impl Sharing {
    fn from_report(report: &Report) -> Self {
        Self {
            version: report.version,
            everyone: report.shared_with_everyone,
            roles: report.role_ids.clone(),
            dirty: false,
        }
    }
}

/// A confirmation the dialog is asking. A delete holds the version the
/// reader saw when they asked, so a report saved meanwhile refuses it as a
/// conflict instead of being deleted unseen.
#[derive(Clone, Copy, PartialEq)]
enum Confirm {
    Copy,
    Delete(i64),
    /// A schedule of the reader's, by id and version.
    Unsubscribe(i64, i64),
}

/// A drill-down: a group's own value, shown as `label: value`. It travels
/// in the address as `d<n>` (the column) and `v<n>` (its value as JSON, or
/// a date bucket's `{"min","max"}` days; no `v<n>` is the empty group), with
/// `rows=1` when the page shows the records behind it, so a link and the CSV
/// repeat it.
#[derive(Clone)]
struct Drill {
    filter: FilterDef,
    /// Filled from the reader's columns when the page draws.
    label: String,
}

/// Drill-downs one page holds at most (one per grouping).
const MAX_DRILL: usize = 2;

/// The drill-downs an address carries: a column and one scalar value, a
/// bucket's day range, or none for the empty group. The run still resolves
/// each column against the reader's own catalog and checks the value, so
/// nothing here is trusted.
pub(crate) fn drill_keys(query: &HashMap<String, String>) -> Vec<FilterDef> {
    (0..MAX_DRILL)
        .map_while(|n| {
            let column = query
                .get(&format!("d{n}"))
                .filter(|c| !c.is_empty() && c.len() <= 256)?;
            let day = |v: Option<&Value>| {
                v.and_then(Value::as_str)
                    .and_then(|s| s.parse::<jiff::civil::Date>().ok())
                    .is_some_and(|d| d.year() >= 1)
            };
            let (test, value) = match query.get(&format!("v{n}")) {
                None => ("empty", Value::Null),
                Some(text) if text.len() <= 512 => match serde_json::from_str::<Value>(text) {
                    Ok(value @ (Value::String(_) | Value::Number(_) | Value::Bool(_))) => {
                        ("equals", value)
                    }
                    Ok(Value::Object(range))
                        if range.len() == 2 && day(range.get("min")) && day(range.get("max")) =>
                    {
                        ("range", Value::Object(range))
                    }
                    _ => return None,
                },
                Some(_) => return None,
            };
            Some(FilterDef {
                column: column.clone(),
                test: test.into(),
                value,
                ask: false,
            })
        })
        .collect()
}

pub(crate) struct Show {
    pages: Pages,
    pub(crate) framed: bool,
    id: i64,
    /// A built-in report's key, read-only and copyable; `None` for a stored one.
    builtin: Option<String>,
    tab: String,
    /// `a<i>` (and `a<i>_to` for a range) by filter position, as typed.
    answers: BTreeMap<String, String>,
    page: usize,
    drill: Vec<Drill>,
    report: Option<Report>,
    builder: Option<Builder>,
    sharing: Option<Sharing>,
    hosts: BTreeMap<&'static str, (Vec<String>, ListColumns)>,
    exports_columns: KeptColumns,
    schedules_columns: KeptColumns,
    drillable: Vec<result::Drillable>,
    /// The drawn summary's groupings, as `(spec, label, bucket)`.
    grouped: Vec<(String, String, Option<&'static str>)>,
    /// A summary or matrix shown as the records behind it (a drill-down).
    as_rows: bool,
    /// The last run was too heavy for a page: downloads, which read under
    /// the same bounds, are not offered; Prepare is.
    too_heavy: bool,
    confirm: Option<Confirm>,
    phrase_error: String,
    flash: Option<(StatusKind, String)>,
    schedule: schedule::Draft,
}

#[derive(Template)]
#[template(path = "reports_show.html")]
struct ShowView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    facts: Html,
    tabs: Html,
    body: Html,
    dialog: Html,
}

/// The run answers an address carries, typed by each ask filter's test:
/// a list for one-of, a range from `a<i>` and `a<i>_to`, text otherwise.
/// An answer left blank is `null`, so that filter is skipped rather than
/// falling back to its stored value; an unanswered one keeps the stored value.
pub(crate) fn answers(report: &Report, typed: &BTreeMap<String, String>) -> BTreeMap<usize, Value> {
    let mut out = BTreeMap::new();
    for (i, filter) in report
        .definition
        .filters
        .iter()
        .enumerate()
        .filter(|(_, f)| f.ask)
    {
        let text = |key: String| {
            typed
                .get(&key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let answered = |key: String| typed.contains_key(&key);
        if !answered(format!("a{i}")) && !answered(format!("a{i}_to")) {
            continue;
        }
        let value = match filter.test.as_str() {
            "range" => {
                let (min, max) = (text(format!("a{i}")), text(format!("a{i}_to")));
                if min.is_none() && max.is_none() {
                    Value::Null
                } else {
                    json!({"min": min, "max": max})
                }
            }
            "one_of" => match text(format!("a{i}")) {
                Some(list) => Value::Array(
                    list.split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(|v| json!(v))
                        .collect(),
                ),
                None => Value::Null,
            },
            _ => text(format!("a{i}")).map_or(Value::Null, |v| json!(v)),
        };
        out.insert(i, value);
    }
    out
}

/// An ask filter's stored value as its box shows it: a list joined with
/// commas, a range's `min` (or `max` for the `to` box), text as is.
fn stored_text(filter: &FilterDef, to: bool) -> String {
    let text = |value: &Value| match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match (filter.test.as_str(), &filter.value) {
        ("range", range) => text(&range[if to { "max" } else { "min" }]),
        (_, Value::Array(values)) => values.iter().map(text).collect::<Vec<_>>().join(", "),
        (_, value) if !to => text(value),
        _ => String::new(),
    }
}

/// The `a<i>` keys of a query, bounded by the definition's filter limit.
pub(crate) fn answer_keys(query: &HashMap<String, String>) -> BTreeMap<String, String> {
    query
        .iter()
        .filter(|(key, value)| {
            key.strip_prefix('a')
                .map(|rest| rest.trim_end_matches("_to"))
                .and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| n < bilibi_grid::MAX_FILTERS)
                && value.len() <= 256
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

impl Show {
    /// A built-in report, at `/built-in-reports/{key}`.
    pub fn builtin(pages: Pages, key: String, query: &HashMap<String, String>) -> Result<Self> {
        let mut show = Self::new(pages, 0, query)?;
        show.builtin = Some(key);
        Ok(show)
    }

    pub fn new(pages: Pages, id: i64, query: &HashMap<String, String>) -> Result<Self> {
        let kept = |page, columns| {
            KeptColumns::later(pages.views.clone(), page, columns, &Default::default())
        };
        // columns: EXPORTS
        let exports =
            ListColumns::mount("report-exports", export_columns()).map_err(|_| Error::Internal)?;
        // columns: SCHEDULES
        let schedules = ListColumns::mount("report-schedules", schedule::columns())
            .map_err(|_| Error::Internal)?;
        let exports_columns = kept("base-reports-exports", exports);
        let schedules_columns = kept("base-reports-schedules", schedules);
        let mut show = Self {
            pages,
            framed: false,
            id,
            builtin: None,
            tab: "result".into(),
            answers: BTreeMap::new(),
            page: 0,
            drill: Vec::new(),
            report: None,
            builder: None,
            sharing: None,
            hosts: BTreeMap::new(),
            exports_columns,
            schedules_columns,
            drillable: Vec::new(),
            grouped: Vec::new(),
            as_rows: false,
            too_heavy: false,
            confirm: None,
            phrase_error: String::new(),
            flash: None,
            schedule: schedule::Draft::default(),
        };
        show.params(query);
        Ok(show)
    }
    pub fn title(&self) -> Option<String> {
        self.report.as_ref().map(|r| r.name.clone())
    }

    fn params(&mut self, query: &HashMap<String, String>) {
        let tab = query
            .get("tab")
            .filter(|t| TABS.iter().any(|(key, _)| key == t))
            .cloned()
            .unwrap_or_else(|| "result".into());
        // Opening the editor starts from the saved report unless a changed
        // draft is waiting there.
        if tab == "definition" && self.tab != tab && !self.builder.as_ref().is_some_and(|b| b.dirty)
        {
            self.builder = None;
        }
        if tab == "sharing" && self.tab != tab && !self.sharing.as_ref().is_some_and(|s| s.dirty) {
            self.sharing = None;
        }
        self.tab = tab;
        self.page = params::positive_integer(query.get("page").map(String::as_str))
            .map_or(0, |p| {
                p.saturating_sub(1).min(bilibi_grid::MAX_OFFSET as u64) as usize
            });
        self.answers = answer_keys(query);
        self.as_rows = query.get("rows").is_some_and(|v| v == "1");
        self.drill = drill_keys(query)
            .into_iter()
            .map(|filter| Drill {
                filter,
                label: String::new(),
            })
            .collect();
    }
    fn query(&self) -> HashMap<String, String> {
        // A blank answer stays: it means "no filter", not "the stored value".
        let mut query: HashMap<String, String> = self
            .answers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if self.tab != "result" {
            query.insert("tab".into(), self.tab.clone());
        }
        if self.page > 0 {
            query.insert("page".into(), (self.page + 1).to_string());
        }
        if self.as_rows {
            query.insert("rows".into(), "1".into());
        }
        for (n, drill) in self.drill.iter().enumerate() {
            query.insert(format!("d{n}"), drill.filter.column.clone());
            if !drill.filter.value.is_null() {
                query.insert(format!("v{n}"), drill.filter.value.to_string());
            }
        }
        query
    }

    /// The report as the reader may see it now. Gone or unshared is the
    /// page's 404. The editor on screen is a draft of the version it shows:
    /// when someone saves a newer one, it keeps its base version (changed or
    /// not), so its save is refused as a conflict, never applied over theirs.
    async fn load(&mut self, db: &Db, scope: &Scope) -> Result<Report> {
        let report = match &self.builtin {
            Some(key) => self.pages.reports.builtin(db, scope, key).await,
            None => self.pages.reports.get(db, scope, self.id).await,
        }
        .map_err(page_error)?;
        let fresh = self
            .report
            .as_ref()
            .is_none_or(|r| r.version != report.version);
        let drafting = self.tab == "definition" || self.builder.as_ref().is_some_and(|b| b.dirty);
        if self.builder.is_none() || (fresh && !drafting) {
            self.builder = Some(Builder::from_report(&report));
        }
        // The Sharing form keeps the version it was drawn at the same way.
        let sharing = self.tab == "sharing" || self.sharing.as_ref().is_some_and(|s| s.dirty);
        if self.sharing.is_none() || (fresh && !sharing) {
            self.sharing = Some(Sharing::from_report(&report));
        }
        self.report = Some(report.clone());
        Ok(report)
    }

    /// Answers `Some((path, flash))` when the event leaves this page.
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<(String, Option<String>)>> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let shown = self.report.as_ref().map(|r| r.version);
        let report = self.load(db, scope).await?;
        match get("type").ok_or(Error::Invalid)? {
            "clear-flash" => clear_flash(&mut self.flash, value),
            "answer" => {
                let posted = params::form_values_checked(value, "ask", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.answers = answer_keys(&posted);
                self.page = 0;
            }
            "page" => {
                self.page = params::positive_integer(get("page"))
                    .map_or(0, |p| p.saturating_sub(1) as usize);
            }
            // The pager's page-size form: a report's page size is a setting.
            "filters" => {}
            // The table on screen: a summary's records once drilled into.
            table @ ("grid" | "exports_grid" | "schedules_grid") => {
                let tab = match table {
                    "exports_grid" => "exports",
                    "schedules_grid" => "schedules",
                    _ if report.kind == Kind::Rows || self.as_rows => "rows",
                    _ => "summary",
                };
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                // The exports and schedules tables keep their columns on the
                // account; a result's columns are the report's own.
                let outcome = match tab {
                    "exports" => Some(self.exports_columns.handle(db, scope, &values).await),
                    "schedules" => Some(self.schedules_columns.handle(db, scope, &values).await),
                    _ => self
                        .hosts
                        .get_mut(tab)
                        .map(|(_, host)| host.handle(&values)),
                };
                if let Some(ColumnsOutcome::Sort(_)) = outcome {
                    return Err(Error::Invalid);
                }
            }
            "drill" => self.drill_line(get("line"), report.definition.min_count.is_some()),
            "undrill" => {
                match params::positive_integer(get("index")) {
                    Some(n) if (n as usize) <= self.drill.len() => {
                        self.drill.remove(n as usize - 1);
                        if report.definition.min_count.is_some()
                            && self.drill.len() < report.definition.groupings.len()
                        {
                            self.drill.clear();
                            self.as_rows = false;
                        }
                    }
                    _ => {
                        self.drill.clear();
                        self.as_rows = false;
                    }
                }
                self.page = 0;
            }
            "edit_definition" if report.owned => {
                if let Some(builder) = self.builder.as_mut() {
                    builder.read(value);
                }
            }
            "add_filter" if report.owned => {
                if let Some(builder) = self.builder.as_mut() {
                    builder.add_filter();
                }
            }
            "remove_filter" if report.owned => {
                if let (Some(builder), Some(index)) = (
                    self.builder.as_mut(),
                    get("index").and_then(|i| i.parse().ok()),
                ) {
                    builder.remove_filter(index);
                }
            }
            "reset_definition" => self.builder = Some(Builder::from_report(&report)),
            "save_definition" if report.owned => {
                self.save_definition(db, scope, credential, &report, value)
                    .await?
            }
            // Discard changes is a submit of the Sharing form (see `sharing`), so
            // the browser resets the form's controls with the server's draft.
            "save_sharing" if get("discard").is_some() => {
                self.sharing = Some(Sharing::from_report(&report))
            }
            "open_schedule" if self.pages.can(db, scope).await?.schedule => {
                self.schedule.open = true
            }
            "close_schedule" => self.schedule = schedule::Draft::default(),
            "edit_schedule" => self.schedule.read(value)?,
            "subscribe" => {
                self.schedule.errors.clear();
                let input = self.schedule.input(report.id);
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "subscribe",
                        "base.reports.subscribe",
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.schedule = schedule::Draft::default();
                        self.flash = Some((
                            StatusKind::Success,
                            "Scheduled. The bell and an email tell you each time it is delivered."
                                .into(),
                        ));
                    }
                    Err(error) => match refusal(error, "schedule reports")? {
                        Refusal::Fields(fields) => self.schedule.errors = fields,
                        Refusal::Message(message) => {
                            self.flash = Some((StatusKind::Error, message))
                        }
                    },
                }
            }
            "pause_schedule" => {
                if let Some((id, version, Some(paused))) = schedule::parse(get("schedule")) {
                    let input = json!({"subscription": id, "version": version, "paused": paused});
                    match self
                        .pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "pause_schedule",
                            "base.reports.pause_subscription",
                            input,
                        )
                        .await
                    {
                        Ok(_) => {
                            self.flash = Some((
                                StatusKind::Success,
                                if paused {
                                    "Schedule paused."
                                } else {
                                    "Schedule resumed."
                                }
                                .into(),
                            ))
                        }
                        Err(error) => self.refused(refusal(error, "schedule reports")?),
                    }
                }
            }
            "request_unsubscribe" => {
                if let Some((id, version, _)) = schedule::parse(get("schedule")) {
                    self.confirm = Some(Confirm::Unsubscribe(id, version));
                }
            }
            "unsubscribe" => {
                if let Some(Confirm::Unsubscribe(id, version)) = self.confirm.take() {
                    let input = json!({"subscription": id, "version": version});
                    match self
                        .pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "unsubscribe",
                            "base.reports.unsubscribe",
                            input,
                        )
                        .await
                    {
                        Ok(_) => {
                            self.flash = Some((StatusKind::Success, "Schedule deleted.".into()))
                        }
                        Err(error) => self.refused(refusal(error, "schedule reports")?),
                    }
                }
            }
            // Checked before the browser is sent to the file, so a PDF this
            // result cannot make is refused here in words, not as a 403.
            "download_pdf" => {
                let input = RunInput {
                    answers: answers(&report, &self.answers),
                    drill: self.drill.iter().map(|d| d.filter.clone()).collect(),
                    page: 0,
                    as_rows: self.as_rows,
                    background: false,
                };
                let check = match report.builtin {
                    Some(key) => {
                        self.pages
                            .reports
                            .exportable_builtin(db, scope, key, &input, crate::Format::Pdf)
                            .await
                    }
                    None => {
                        self.pages
                            .reports
                            .exportable(db, scope, report.id, &input, crate::Format::Pdf)
                            .await
                    }
                };
                match check {
                    Ok(()) => return Ok(Some((self.export_href(&report, true), None))),
                    Err(ReportError::Database(error)) => return Err(error),
                    Err(ReportError::Forbidden) => {
                        self.refused(Refusal::Message(bilibi_ui::forbidden("export reports")))
                    }
                    Err(refused) => self.refused(Refusal::Message(refused.to_string())),
                }
            }
            "prepare_export" => {
                let format = match get("format") {
                    Some("pdf") => "pdf",
                    _ => "csv",
                };
                let input = json!({"id": report.id, "format": format, "answers": agent_answers(&answers(&report, &self.answers))});
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "prepare_export",
                        "base.reports.prepare_export",
                        input,
                    )
                    .await
                {
                    Ok(_) => {
                        self.flash = Some((
                            StatusKind::Success,
                            "Preparing your export. The bell tells you when it is ready.".into(),
                        ))
                    }
                    Err(error) => self.refused(refusal(error, "export reports")?),
                }
            }
            "save_sharing" if report.owned => {
                self.save_sharing(db, scope, credential, value).await?
            }
            "request_copy" => self.confirm = Some(Confirm::Copy),
            "request_delete" if report.owned => {
                self.phrase_error.clear();
                self.confirm = Some(Confirm::Delete(shown.unwrap_or(report.version)))
            }
            "cancel_confirm" => {
                self.phrase_error.clear();
                self.confirm = None;
            }
            "copy" if self.confirm == Some(Confirm::Copy) => {
                self.confirm = None;
                match self
                    .pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "copy",
                        "base.reports.copy",
                        match report.builtin {
                            Some(key) => json!({"builtin": key}),
                            None => json!({"id": report.id}),
                        },
                    )
                    .await
                {
                    Ok(result) => {
                        let id = result["id"].as_i64().ok_or(Error::Internal)?;
                        return Ok(Some((
                            format!("{}?tab=definition", report_path(id)),
                            Some("Your copy is saved. Change it as you like.".into()),
                        )));
                    }
                    Err(error) => self.refused(refusal(error, "build reports")?),
                }
            }
            "delete" if matches!(self.confirm, Some(Confirm::Delete(_))) => {
                let Some(Confirm::Delete(version)) = self.confirm.take() else {
                    return Ok(None);
                };
                let call_scope = scope
                    .clone()
                    .presenting_deletion_phrase(ConfirmPhrase::posted(value));
                match self
                    .pages
                    .submit(
                        db,
                        &call_scope,
                        credential,
                        "delete",
                        "base.reports.delete",
                        json!({"id": report.id, "version": version}),
                    )
                    .await
                {
                    Ok(_) => {
                        return Ok(Some((
                            super::INDEX.into(),
                            Some(format!("{} was deleted.", report.name)),
                        )));
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Refused(line))) => {
                        self.phrase_error = line;
                        self.confirm = Some(Confirm::Delete(version));
                    }
                    Err(error) => self.refused(refusal(error, "change this report")?),
                }
            }
            // A control drawn for an earlier state (a dialog already closed,
            // a report no longer the reader's): the redraw shows why.
            "copy" | "delete" | "edit_definition" | "add_filter" | "remove_filter"
            | "save_definition" | "save_sharing" | "request_delete" => {}
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }

    fn refused(&mut self, refusal: Refusal) {
        let message = match refusal {
            Refusal::Message(message) => message,
            Refusal::Fields(fields) => fields.into_values().flatten().collect::<Vec<_>>().join(" "),
        };
        self.flash = Some((StatusKind::Error, message));
    }

    /// Narrows the run to a drawn summary line's own groups. Bucketed
    /// groups (a month, a quarter) are not drill targets.
    /// Shows the records behind a drawn line (or, for `total`, behind the
    /// whole result), narrowed by that line's own groups: equals for a value,
    /// the period's first and last day for a date bucket.
    fn drill_line(&mut self, line: Option<&str>, leaf_only: bool) {
        if line == Some("total") {
            if leaf_only {
                return;
            }
            self.as_rows = true;
            self.page = 0;
            return;
        }
        let Some(line) = line
            .and_then(|l| l.parse::<usize>().ok())
            .and_then(|n| self.drillable.get(n))
        else {
            return;
        };
        if leaf_only && line.subtotal {
            return;
        }
        let depth = if line.subtotal {
            line.keys.len().saturating_sub(1)
        } else {
            line.keys.len()
        };
        let mut added = Vec::new();
        for (key, (spec, label, bucket)) in line.keys.iter().zip(&self.grouped).take(depth) {
            if self.drill.iter().any(|d| &d.filter.column == spec) {
                continue;
            }
            let shown = result::key_text(key, *bucket);
            let (test, value) = match bucket {
                _ if key.is_null() => ("empty", Value::Null),
                Some(bucket) => match result::bucket_days(key, bucket) {
                    Some((min, max)) => ("range", json!({"min": min, "max": max})),
                    None => continue,
                },
                None => ("equals", key.get("stored_id").unwrap_or(key).clone()),
            };
            added.push(Drill {
                filter: FilterDef {
                    column: spec.clone(),
                    test: test.into(),
                    value,
                    ask: false,
                },
                label: format!(
                    "{label}: {}",
                    if key.is_null() {
                        "(none)".into()
                    } else {
                        shown
                    }
                ),
            });
        }
        self.drill.extend(added);
        self.drill.truncate(MAX_DRILL);
        self.as_rows = true;
        self.page = 0;
    }

    async fn save_definition(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        report: &Report,
        value: &Value,
    ) -> Result<()> {
        let Some(builder) = self.builder.as_mut() else {
            return Ok(());
        };
        builder.read(value);
        builder.errors.clear();
        let input = builder.input(report);
        match self
            .pages
            .submit(
                db,
                scope,
                credential,
                "save_definition",
                "base.reports.update",
                input,
            )
            .await
        {
            Ok(_) => {
                self.report = None;
                self.builder = None;
                self.drill.clear();
                self.page = 0;
                self.flash = Some((StatusKind::Success, "Report saved.".into()));
            }
            Err(error) => match refusal(error, "change this report")? {
                Refusal::Fields(fields) => builder.errors = fields,
                Refusal::Message(message) if message == ReportError::Conflict.to_string() => {
                    self.flash = Some((StatusKind::Error, STALE_DRAFT.into()))
                }
                Refusal::Message(message) => self.flash = Some((StatusKind::Error, message)),
            },
        }
        Ok(())
    }

    async fn save_sharing(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let Some(sharing) = self.sharing.as_mut() else {
            return Ok(());
        };
        let everyone = value.get("share[everyone]").and_then(Value::as_str) == Some("true");
        let roles: Vec<i64> = value
            .get("share[roles][]")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|v| v.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        let input = json!({"id": self.id, "version": sharing.version, "everyone": everyone, "roles": roles});
        sharing.everyone = everyone;
        sharing.roles = roles;
        match self
            .pages
            .submit(
                db,
                scope,
                credential,
                "save_sharing",
                "base.reports.share",
                input,
            )
            .await
        {
            Ok(_) => {
                self.report = None;
                self.sharing = None;
                self.flash = Some((
                    StatusKind::Success,
                    "Sharing saved. People run it with their own access.".into(),
                ))
            }
            Err(error) => match refusal(error, "share reports")? {
                Refusal::Message(message) if message == ReportError::Conflict.to_string() => {
                    if let Some(sharing) = self.sharing.as_mut() {
                        sharing.dirty = true;
                    }
                    self.flash = Some((StatusKind::Error, STALE_SHARING.into()))
                }
                refusal => self.refused(refusal),
            },
        }
        Ok(())
    }

    pub async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let report = self.load(db, scope).await?;
        let can = self.pages.can(db, scope).await?;
        if (self.tab == "sharing" && !report.owned)
            || (self.tab == "schedule" && !schedule::offered(&report, can))
        {
            self.tab = "result".into();
        }
        let facts = self.facts(db, scope, &report).await?;
        let path = page_path(&report);
        let hrefs: Vec<(String, &str, bool)> = TABS
            .iter()
            .filter(|(key, _)| {
                (*key != "sharing" || report.owned)
                    && (*key != "schedule" || schedule::offered(&report, can))
            })
            .map(|(key, label)| {
                let mut query = self.query();
                query.remove("page");
                if *key == "result" {
                    query.remove("tab");
                } else {
                    query.insert("tab".into(), (*key).into());
                }
                (params::address(&path, &query), *label, self.tab == *key)
            })
            .collect();
        let tabs = render(Tabs {
            id: "report-tabs",
            label: "Report views",
            tabs: hrefs
                .iter()
                .map(|(href, label, current)| Tab::patch(href, label, *current))
                .collect(),
            ..Tabs::default()
        })?;
        let body = match self.tab.as_str() {
            "definition" => self.definition(db, scope, &report, can).await?,
            "sharing" => self.sharing(db, scope, &report, can).await?,
            "schedule" => self.schedules(db, scope, &report, can).await?,
            _ => self.result(db, scope, &report, can).await?,
        };
        // After the body: a run too heavy for the page withdraws the downloads.
        let header = self.header(&report, can)?;
        let dialog = match self.confirm {
            Some(Confirm::Copy) => {
                let consequence = format!("Duplicate {}?", report.name);
                render(ConfirmDialog{ id: "report-copy-confirm",
                    consequence: &consequence,
                    detail: "You get your own copy to change. It is not shared with anyone until you share it.",
                    confirm: "Duplicate",
                    working: "Duplicating…",
                    confirm_event: "copy",
                    cancel_event: "cancel_confirm",
                })?
            }
            Some(Confirm::Unsubscribe(..)) => render(ConfirmDialog{ id: "report-unsubscribe-confirm",
                consequence: "Delete this schedule?",
                detail:
                    "Its deliveries stop, for everyone it reached, and its history goes with it.",
                confirm: "Delete",
                working: "Deleting…",
                confirm_event: "unsubscribe",
                cancel_event: "cancel_confirm",
            }.destructive())?,
            Some(Confirm::Delete(_)) => {
                let schedules = self
                    .pages
                    .reports
                    .schedule_count(db, scope, report.id)
                    .await
                    .map_err(page_error)?;
                let roles = report.role_ids.len();
                let audience = if report.shared_with_everyone {
                    Some("everyone who can run reports".to_owned())
                } else if roles == 1 {
                    Some("1 role".to_owned())
                } else if roles > 1 {
                    Some(format!("{roles} roles"))
                } else {
                    None
                };
                let sched = match schedules {
                    0 => None,
                    1 => Some("1 delivery schedule".to_owned()),
                    n => Some(format!("{n} delivery schedules")),
                };
                let detail = match (audience, sched) {
                    (None, None) => {
                        "Removes this saved report definition and cannot be restored.".to_owned()
                    }
                    (Some(aud), None) => {
                        format!("Removes access for {aud}, and the report cannot be restored.")
                    }
                    (None, Some(s)) => {
                        format!("Stops {s} and removes this report, which cannot be restored.")
                    }
                    (Some(aud), Some(s)) => format!(
                        "Stops {s}, removes access for {aud}, and cannot be restored."
                    ),
                };
                let consequence = format!("Delete “{}”?", report.name);
                ConfirmDialog {
                    id: "report-delete-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Delete",
                    working: "Deleting…",
                    confirm_event: "delete",
                    cancel_event: "cancel_confirm",
                }
                .typed(
                    &ConfirmPhrase::new(
                        "report-delete-phrase",
                        bilibi_tenancy::deletion_phrase(&report.name),
                    )
                    .error(&self.phrase_error),
                )
                .map_err(|_| Error::Internal)?
            }
            None => Html::EMPTY,
        };
        ShowView {
            flash: flash_map(&self.flash),
            header,
            facts,
            tabs,
            body,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }

    /// The file of the result shown: its answers, drill-downs and records
    /// view in the address.
    fn export_href(&self, report: &Report, pdf: bool) -> String {
        let mut query = self.query();
        query.retain(|k, _| k.starts_with(['a', 'd', 'v']) || k == "rows");
        if pdf {
            query.insert("format".into(), "pdf".into());
        }
        params::address(&format!("{}/export", page_path(report)), &query)
    }

    fn header(&self, report: &Report, can: Can) -> Result<Html> {
        let mut actions = render(BackLink {
            href: super::INDEX,
            id: "report-back",
            title: "Back to reports",
            ..BackLink::default()
        })?;
        if can.export && !self.too_heavy {
            actions.push(&render(Button {
                id: "report-export",
                href: &self.export_href(report, false),
                body: Html::text("Download CSV"),
                ..Button::default()
            })?);
            actions.push(&render(Button {
                id: "report-export-pdf",
                button_type: "button",
                event: "download_pdf",
                working: "Checking…",
                body: Html::text("Download PDF"),
                ..Button::default()
            })?);
        }
        if can.author {
            actions.push(&render(IconButton {
                id: "report-copy",
                event: "request_copy",
                ..IconButton::duplicate("Duplicate report")
            })?);
        }
        if can.author && report.owned {
            actions.push(&render(Button {
                id: "report-delete",
                button_type: "button",
                event: "request_delete",
                variant: ButtonVariant::Danger,
                body: Html::text("Delete"),
                ..Button::default()
            })?);
        }
        render(Header {
            title: Html::text(&report.name),
            subtitle: &report.description,
            actions,
            ..Header::default()
        })
    }

    async fn facts(&self, db: &mut Db, scope: &Scope, report: &Report) -> Result<Html> {
        let types = self
            .pages
            .reports
            .record_types(db, scope, report.definition.oversight)
            .await
            .map_err(page_error)?;
        let label = types
            .iter()
            .find(|(id, _)| *id == report.record_type)
            .map_or(report.record_type.as_str(), |(_, l)| l.as_str());
        let sharing = if !report.owned {
            "Shared with you".to_owned()
        } else if report.shared_with_everyone {
            "Everyone who can run reports".to_owned()
        } else if report.role_ids.is_empty() {
            "Only you".to_owned()
        } else {
            format!(
                "{} role{}",
                report.role_ids.len(),
                if report.role_ids.len() == 1 { "" } else { "s" }
            )
        };
        render(Card {
            id: "report-facts",
            body: render(Facts {
                id: "report-facts-list",
                items: vec![
                    Fact {
                        title: "Records",
                        id: "report-record-type",
                        value: Html::text(label),
                    },
                    Fact {
                        title: "Kind",
                        id: "report-kind",
                        value: Html::text(kind_label(report.kind)),
                    },
                    Fact {
                        title: "Shared",
                        id: "report-sharing",
                        value: Html::text(&sharing),
                    },
                ],
            })?,
            ..Card::default()
        })
    }

    async fn result(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        report: &Report,
        can: Can,
    ) -> Result<Html> {
        let mut out = Html::EMPTY;
        let offered = self.offered(db, scope, report).await;
        let asks: Vec<(usize, &FilterDef)> = report
            .definition
            .filters
            .iter()
            .enumerate()
            .filter(|(_, f)| f.ask)
            .collect();
        if !asks.is_empty() {
            out.push(&self.ask_form(&asks, &offered)?);
        }
        // A drill-down read from the address is named here, from the
        // reader's own columns; one drilled on this page keeps its label.
        for drill in self.drill.iter_mut().filter(|d| d.label.is_empty()) {
            let info = offered.iter().find(|c| c.spec == drill.filter.column);
            let column = info.map_or(drill.filter.column.as_str(), |c| c.label.as_str());
            let value = match &drill.filter.value {
                Value::Null => "(none)".into(),
                Value::Object(range) => format!(
                    "{} to {}",
                    range.get("min").map_or_else(String::new, result::cell),
                    range.get("max").map_or_else(String::new, result::cell)
                ),
                value if info.is_some_and(|c| c.ty == "choice") => {
                    crate::naming::enum_label(&result::cell(value))
                }
                value => result::cell(value),
            };
            drill.label = format!("{column}: {value}");
        }
        if self.as_rows && report.kind != Kind::Rows {
            out.push(&self.breadcrumb(report.kind)?);
        }
        let input = RunInput {
            answers: answers(report, &self.answers),
            drill: self.drill.iter().map(|d| d.filter.clone()).collect(),
            page: self.page,
            as_rows: self.as_rows,
            background: false,
        };
        let can_prepare = can.export && report.can_prepare(&input);
        let mut fits_prepared = true;
        let run = match match report.builtin {
            Some(key) => self.pages.reports.run_builtin(db, scope, key, &input).await,
            None => self.pages.reports.run(db, scope, report.id, &input).await,
        } {
            // A drill-down's lighter read says nothing about the whole result.
            Ok(run) if self.as_rows => run,
            Ok(run) => {
                self.too_heavy = false;
                run
            }
            Err(
                error @ (ReportError::NotFound | ReportError::Forbidden | ReportError::Database(_)),
            ) => return Err(page_error(error)),
            Err(ReportError::Invalid(fields)) => {
                let message = fields.into_values().flatten().collect::<Vec<_>>().join(" ");
                out.push(&alert(
                    "report-run-refused",
                    StatusKind::Error,
                    &format!("This answer does not fit the report: {message}"),
                )?);
                return Ok(out);
            }
            // Too heavy for a page: offer the background export right here.
            Err(error @ ReportError::TooHeavy(_)) => {
                self.too_heavy = true;
                out.push(&alert(
                    "report-run-refused",
                    StatusKind::Warning,
                    &error.to_string(),
                )?);
                if can_prepare {
                    out.push(&self.exports(db, scope, report, fits_prepared).await?);
                }
                return Ok(out);
            }
            Err(error) => {
                out.push(&alert(
                    "report-run-refused",
                    StatusKind::Error,
                    &error.to_string(),
                )?);
                return Ok(out);
            }
        };
        if !run.left_out.is_empty() {
            let message = format!(
                "Left out because your access does not include them: {}.",
                run.left_out.join(", ")
            );
            out.push(&alert("report-left-out", StatusKind::Info, &message)?);
        }
        if let Some(status) = run.oversight_status() {
            out.push(&alert(
                "report-oversight-status",
                StatusKind::Info,
                &status,
            )?);
        }
        let body = match &run.result {
            RunResult::Rows {
                columns,
                rows,
                pages,
                total,
                page,
                page_size,
                totals,
            } => {
                if can.export {
                    let cap = self
                        .pages
                        .reports
                        .export_rows(db, scope)
                        .await
                        .map_err(page_error)?;
                    if *total as usize > cap {
                        let prepared = if can_prepare {
                            Some(
                                self.pages
                                    .reports
                                    .queued_rows(db, scope)
                                    .await
                                    .map_err(page_error)?,
                            )
                        } else {
                            None
                        };
                        fits_prepared = prepared.is_some_and(|limit| *total as usize <= limit);
                        let message =
                            report.export_hint(*total, cap, prepared, can.author && report.owned);
                        out.push(&alert("report-export-cap", StatusKind::Info, &message)?);
                    }
                }
                let builtins = result::row_columns(columns);
                let workspace = self.framed;
                let host = self.host("rows", &builtins)?;
                let sizes = [*page_size as u64];
                let list = result::RowsPage {
                    columns,
                    rows,
                    pages,
                    workspace,
                    total: *total,
                    page: *page,
                    page_size: *page_size,
                    totals: totals.as_deref(),
                };
                result::rows(host, &list, &sizes)?
            }
            summary @ RunResult::Summary { groupings, .. } => {
                self.grouped = groupings
                    .iter()
                    .map(|(c, bucket)| (c.spec.clone(), c.label.clone(), *bucket))
                    .collect();
                let matrix = (report.kind == Kind::Matrix && !report.definition.oversight)
                    .then(|| result::matrix_columns(summary))
                    .flatten();
                if report.kind == Kind::Matrix && matrix.is_none() && !report.definition.oversight {
                    let message = format!(
                        "Over {} columns, so shown as a summary (filter or choose a smaller grouping).",
                        result::MAX_ACROSS
                    );
                    out.push(&alert("report-matrix-wide", StatusKind::Info, &message)?);
                }
                let (html, drillable) = match matrix {
                    Some(builtins) => {
                        let host = self.host("matrix", &builtins)?;
                        result::matrix(&report.name, host, summary, &run.timezone, &run.mode)?
                    }
                    None => {
                        let builtins = result::summary_columns(summary);
                        let host = self.host("summary", &builtins)?;
                        result::summary(
                            &report.name,
                            host,
                            summary,
                            !report.definition.oversight,
                            report.definition.min_count.is_some(),
                            &run.timezone,
                            &run.mode,
                        )?
                    }
                };
                self.drillable = drillable;
                html
            }
        };
        let flat = matches!(run.result, RunResult::Rows { .. });
        out.push(&render(Card {
            id: "report-result",
            inner_class: if flat { "p-0" } else { "" },
            body,
            ..Card::default()
        })?);
        if can_prepare {
            out.push(&self.exports(db, scope, report, fits_prepared).await?);
        }
        Ok(out)
    }

    async fn schedules(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        report: &Report,
        can: Can,
    ) -> Result<Html> {
        let display = self.pages.display(db, scope).await?;
        let subscriptions = self
            .pages
            .reports
            .subscriptions(db, scope, report.id)
            .await
            .map_err(page_error)?;
        let roles = if can.share {
            self.pages
                .reports
                .share_roles(db, scope)
                .await
                .map_err(page_error)?
        } else {
            Vec::new()
        };
        let people = if can.share {
            self.pages
                .reports
                .share_people(db, scope)
                .await
                .map_err(page_error)?
        } else {
            Vec::new()
        };
        let host = &mut self.schedules_columns;
        host.ready(db, scope).await?;
        let ids = subscriptions.iter().map(|subscription| subscription.id);
        SCHEDULES.load(db, scope, host, ids).await?;
        let host = &self.schedules_columns;
        schedule::tab(
            host,
            &display,
            &self.schedule,
            &subscriptions,
            &roles,
            &people,
            can,
        )
    }

    /// The reader's prepared exports of this report, and the buttons that
    /// ask for one.
    async fn exports(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        report: &Report,
        fits_prepared: bool,
    ) -> Result<Html> {
        let display = self.pages.display(db, scope).await?;
        let list = self
            .pages
            .reports
            .exports(db, scope, Some(report.id))
            .await
            .map_err(page_error)?;
        let mut rows = Vec::new();
        for export in &list {
            let id = export.id.to_string();
            let when = match super::instant(&display, &export.created_at) {
                Some(i) => {
                    let cell = format!("report-export-at-{id}");
                    render(super::index::UpdatedCell { id: &cell, i })?
                }
                None => Html::text(&export.created_at),
            };
            let state = match export.state {
                "ready" => render(Badge::status(BadgeKind::Success, "Ready"))?,
                "failed" => render(Badge::status(BadgeKind::Danger, "Failed"))?,
                "expired" => render(Badge::status(BadgeKind::Neutral, "Expired"))?,
                _ => render(Badge::status(BadgeKind::Warning, "Preparing"))?,
            };
            let file = match (&export.path, &export.filename) {
                (Some(path), Some(name)) => render(ActionLink {
                    id: &format!("report-export-file-{id}"),
                    icon: "export",
                    title: "Download this export",
                    href: path,
                    body: Html::text(name),
                    ..ActionLink::default()
                })?,
                _ => Html::text(export.message.as_deref().unwrap_or("")),
            };
            let mut row = bilibi_ui::FlexRow::new(id.clone())
                .slot("asked", when)
                .slot("format", Html::text(&export.format.to_uppercase()))
                .slot("state", state)
                .slot(
                    "rows",
                    Html::text(&export.rows.map(|r| r.to_string()).unwrap_or_default()),
                )
                .slot("file", file);
            row.dom_id = Some(format!("report-export-{id}"));
            rows.push(row);
        }
        let host = &mut self.exports_columns;
        host.ready(db, scope).await?;
        let ids = list.iter().map(|export| export.id);
        EXPORTS.load(db, scope, host, ids).await?;
        let mut table = bilibi_ui::FlexTable::new("report-exports", host.flex_columns(), rows);
        host.apply_to(&mut table);
        table.event = "exports_grid";
        table.caption = "Your exports of this report";
        table.framed = false;
        table.empty = Some(bilibi_ui::TableEmpty::Content(Html::text(
            "No prepared exports yet.",
        )));
        if !fits_prepared {
            return if list.is_empty() {
                Ok(Html::EMPTY)
            } else {
                render(Card {
                    id: "report-exports-card",
                    title: "Exports",
                    body: render(table)?,
                    ..Card::default()
                })
            };
        }
        let mut actions = render(Button {
            id: "report-prepare-csv",
            button_type: "button",
            event: "prepare_export",
            name: "format",
            value: "csv",
            working: "Asking…",
            body: Html::text("Prepare CSV"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "report-prepare-pdf",
            button_type: "button",
            event: "prepare_export",
            name: "format",
            value: "pdf",
            working: "Asking…",
            body: Html::text("Prepare PDF"),
            ..Button::default()
        })?);
        let mut body = render(Row {
            parts: vec![actions],
        })?;
        body.push(&render(table)?);
        render(Card {
            id: "report-exports-card",
            title: "Exports",
            body,
            ..Card::default()
        })
    }

    /// The column host of a result table, kept while its columns stay the
    /// same so a reader's arrangement survives each redraw.
    fn host(
        &mut self,
        which: &'static str,
        builtins: &[bilibi_ui::BuiltinColumn],
    ) -> Result<&ListColumns> {
        let key: Vec<String> = builtins
            .iter()
            .map(|b| format!("{}={}", b.id, b.label))
            .collect();
        let stale = self.hosts.get(which).is_none_or(|(held, _)| *held != key);
        if stale {
            // no table: a result's columns are the report's own
            let host = ListColumns::mount(&format!("report-{which}"), builtins.to_vec())
                .map_err(|_| Error::Internal)?;
            self.hosts.insert(which, (key, host));
        }
        Ok(&self.hosts[which].1)
    }

    async fn offered(&self, db: &mut Db, scope: &Scope, report: &Report) -> Vec<ColumnInfo> {
        self.pages
            .reports
            .columns(
                db,
                scope,
                &report.record_type,
                self.builder
                    .as_ref()
                    .map_or(report.definition.oversight, |b| b.oversight),
            )
            .await
            .unwrap_or_default()
    }

    fn ask_form(&self, asks: &[(usize, &FilterDef)], offered: &[ColumnInfo]) -> Result<Html> {
        let mut body = Html::EMPTY;
        for (i, filter) in asks {
            let label = offered
                .iter()
                .find(|c| c.spec == filter.column)
                .map_or(filter.column.as_str(), |c| c.label.as_str());
            let key = format!("a{i}");
            // Until the reader answers, the box shows the stored value the
            // run applies, so what is shown is what runs.
            let answered =
                self.answers.contains_key(&key) || self.answers.contains_key(&format!("{key}_to"));
            let stored = |key: &str| {
                if answered {
                    self.answers.get(key).cloned().unwrap_or_default()
                } else {
                    stored_text(filter, key.ends_with("_to"))
                }
            };
            let field = Field::in_form("ask", &key).id(format!("report-ask-{i}"));
            let html = match filter.test.as_str() {
                "within" => render(
                    field
                        .label(format!("{label} within"))
                        .kind(InputKind::Select)
                        .prompt("Any time")
                        .options(choices(&[
                            ("Today", "today"),
                            ("This week", "this_week"),
                            ("Last 7 days", "last_7_days"),
                            ("Last 30 days", "last_30_days"),
                            ("Last 90 days", "last_90_days"),
                            ("This month", "this_month"),
                            ("This quarter", "this_quarter"),
                            ("This year", "this_year"),
                        ]))
                        .value(stored(&key)),
                )?,
                "range" => {
                    let mut html =
                        render(field.label(format!("{label} from")).value(stored(&key)))?;
                    let to = format!("{key}_to");
                    html.push(&render(
                        Field::in_form("ask", &to)
                            .id(format!("report-ask-{i}-to"))
                            .label(format!("{label} to"))
                            .value(stored(&to)),
                    )?);
                    html
                }
                "one_of" => render(
                    field
                        .label(format!("{label} is one of"))
                        .hint("Separate values with commas.")
                        .value(stored(&key)),
                )?,
                "contains" => render(field.label(format!("{label} contains")).value(stored(&key)))?,
                _ => render(field.label(label).value(stored(&key)))?,
            };
            body.push(&html);
        }
        let actions = render(Button {
            id: "report-ask-run",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Running…",
            body: Html::text("Run"),
            ..Button::default()
        })?;
        render(Card {
            id: "report-ask",
            title: "Ask when run",
            body: render(bilibi_ui::Form {
                id: "report-ask-form",
                event: "answer",
                change: false,
                class: "",
                body,
                actions,
            })?,
            ..Card::default()
        })
    }

    /// Where a drill-down stands: the groups it narrows to, each removable,
    /// and the way back to the summary or matrix it came from.
    fn breadcrumb(&self, kind: Kind) -> Result<Html> {
        let mut parts = Html::EMPTY;
        if self.drill.is_empty() {
            parts.push(&render(Narrowed {
                label: "everything in the total",
                button: Html::EMPTY,
            })?);
        }
        for (n, drill) in self.drill.iter().enumerate() {
            let id = format!("report-undrill-{}", n + 1);
            let index = (n + 1).to_string();
            let label = format!("Stop narrowing to {}", drill.label);
            // Data values keep their own spelling: a badge would capitalise them.
            let button = render(IconButton {
                id: &id,
                kind: IconKind::Neutral,
                event: "undrill",
                name: "index",
                value: &index,
                ..IconButton::new("close", &label)
            })?;
            parts.push(&render(Narrowed {
                label: &drill.label,
                button,
            })?);
        }
        parts.push(&render(Button {
            id: "report-undrill-all",
            button_type: "button",
            event: "undrill",
            body: Html::text(if kind == Kind::Matrix {
                "Back to the matrix"
            } else {
                "Back to the summary"
            }),
            ..Button::default()
        })?);
        render(Breadcrumb { parts: vec![parts] })
    }

    async fn definition(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        report: &Report,
        can: Can,
    ) -> Result<Html> {
        let offered = self.offered(db, scope, report).await;
        let editable = report.owned && can.author;
        let mut out = Html::EMPTY;
        if !editable {
            let message = if can.author {
                "Only the author can change this report. Duplicate it to make your own version."
            } else if report.owned {
                "Ask an administrator for the Author reports permission to edit this report."
            } else {
                "Ask an administrator for the Author reports permission to make your own copy."
            };
            out.push(&alert(
                "report-definition-readonly",
                StatusKind::Info,
                message,
            )?);
        }
        let builder = self
            .builder
            .get_or_insert_with(|| Builder::from_report(report));
        out.push(&builder.render(&offered, editable)?);
        render(Card {
            id: "report-definition",
            body: out,
            ..Card::default()
        })
    }

    async fn sharing(&mut self, db: &Db, scope: &Scope, report: &Report, can: Can) -> Result<Html> {
        if !can.share {
            let message = if report.shared_with_everyone {
                "Shared with everyone who can run reports. Ask an administrator for the Share reports permission to change who it is shared with."
            } else {
                "Ask an administrator for the Share reports permission."
            };
            return render(Card {
                id: "report-sharing",
                body: alert("report-sharing-note", StatusKind::Info, message)?,
                ..Card::default()
            });
        }
        let roles = self
            .pages
            .reports
            .share_roles(db, scope)
            .await
            .map_err(page_error)?;
        let sharing = self
            .sharing
            .get_or_insert_with(|| Sharing::from_report(report))
            .clone();
        let mut body = render(
            Field::in_form("share", "everyone")
                .id("report-share-everyone")
                .label("Everyone who can run reports")
                .kind(InputKind::Checkbox)
                .checked(sharing.everyone)
                .hint("Each person runs it with their own access, so they see only the records and fields they may see."),
        )?;
        let mut picker = MultiSelect::new("report-share-roles", "share[roles]")
            .label("Roles")
            .options(
                roles
                    .iter()
                    .map(|(id, name)| bilibi_ui::Choice::new(name, id.to_string()))
                    .collect(),
            )
            .hint("People holding any of these roles can run it.");
        picker.values = sharing.roles.iter().map(i64::to_string).collect();
        picker.selection_label = ":count role|:count roles".into();
        picker.placeholder = "No roles".into();
        picker.chips = true;
        picker.wrap_chips = true;
        body.push(&render(picker)?);
        let mut actions = render(Button {
            id: "report-share-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Save sharing"),
            ..Button::default()
        })?;
        if sharing.dirty {
            actions.push(&render(Button {
                id: "report-share-reset",
                button_type: "submit",
                name: "discard",
                value: "true",
                body: Html::text("Discard changes"),
                ..Button::default()
            })?);
        }
        render(Card {
            id: "report-sharing",
            body: render(bilibi_ui::Form {
                id: "report-share-form",
                event: "save_sharing",
                change: false,
                class: "",
                body,
                actions,
            })?,
            ..Card::default()
        })
    }
}

/// Run answers in the agent dialect (`definition::schema`'s run input).
fn agent_answers(answers: &std::collections::BTreeMap<usize, Value>) -> Value {
    Value::Array(
        answers
            .iter()
            .map(|(i, value)| match value {
                Value::Array(values) => json!({"filter": i, "values": values}),
                Value::Object(range) => {
                    let mut answer = json!({"filter": i});
                    for key in ["min", "max"] {
                        if let Some(Value::String(bound)) = range.get(key) {
                            answer[key] = json!(bound);
                        }
                    }
                    answer
                }
                other => json!({"filter": i, "value": crate::cell(other)}),
            })
            .collect(),
    )
}

/// The page's own address: a stored report's, or a built-in's.
fn export_columns() -> Vec<bilibi_ui::BuiltinColumn> {
    vec![
        bilibi_ui::BuiltinColumn::new("asked", "Asked"),
        bilibi_ui::BuiltinColumn::new("format", "Format"),
        bilibi_ui::BuiltinColumn::new("state", "State"),
        bilibi_ui::BuiltinColumn::new("rows", "Rows").right(),
        bilibi_ui::BuiltinColumn::new("file", "File"),
    ]
}

fn page_path(report: &Report) -> String {
    match report.builtin {
        Some(key) => format!("{}/{key}", super::BUILTIN_BASE),
        None => report_path(report.id),
    }
}

fn alert(id: &str, kind: StatusKind, message: &str) -> Result<Html> {
    render(Alert {
        kind,
        id,
        body: Html::text(message),
        ..Alert::default()
    })
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::cluster(parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
struct Row {
    parts: Vec<Html>,
}

/// One group a drill-down narrows to, with its remove button.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::removable(label=label, button=button, strong=true) %}{% endcall %}"#,
    ext = "html"
)]
struct Narrowed<'a> {
    label: &'a str,
    button: Html,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::narrowing(id="report-drill", label="Narrowed to", lead="Records behind", parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
struct Breadcrumb {
    parts: Vec<Html>,
}

impl LiveState<Scope, Error> for Show {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.params(values),
                LiveInput::Event(value) => {
                    if let Some((path, message)) = self
                        .event(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(LiveBody {
                            redirect: Some(path),
                            flash: message.map(|message| (StatusKind::Success, message)),
                            ..LiveBody::default()
                        });
                    }
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.query(),
                ..LiveBody::default()
            })
        })
    }
}
