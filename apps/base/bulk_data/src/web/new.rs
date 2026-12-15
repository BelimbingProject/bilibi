//! `/imports/new`: choose any permitted record type and a CSV or JSONL file.
//! `?record_type=<key>` opens with that type chosen, so a page's Import link
//! lands ready to upload. Receiving the file opens its run and goes on to map
//! or start it.
use super::{dismiss, render, view, Pages, INDEX};
use crate::{Format, UploadOptions};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Uploads},
    params,
    upload::UploadSpec,
    ActionLink, Alert, BackLink, Button, ButtonVariant, Card, Choice, Cluster, Combobox, Form,
    Header, Html, StatusKind,
};
use std::collections::HashMap;

/// The line under the page title, shared with `Page::description` so page search matches it.
pub(super) const DESCRIPTION: &str = "Upload a CSV or JSONL file to import records.";
/// The file input's name: the key the page consumes by.
const UPLOAD: &str = "csv";

pub(super) struct Upload {
    pages: Pages,
    uploads: Uploads,
    record_type: String,
    company: String,
    error: Option<String>,
    flash: Option<(StatusKind, String)>,
}

impl Upload {
    /// `query` may name the record type to start with; one the person cannot
    /// import is dropped when the page renders.
    pub(super) fn new(pages: Pages, query: &HashMap<String, String>) -> Self {
        Self {
            pages,
            uploads: Uploads::new([UploadSpec::new(UPLOAD, bilibi_ui::upload::MAX_FILE_SIZE)
                .accept([".csv", "text/csv", ".jsonl", "application/x-ndjson"])
                .not_accepted("Only CSV or JSONL files can be imported.")]),
            record_type: query.get("record_type").cloned().unwrap_or_default(),
            company: String::new(),
            error: None,
            flash: None,
        }
    }

    pub(super) async fn render(&mut self, db: &Db, scope: &Scope) -> Result<String> {
        let pages = self.pages.clone();
        let object = db.get().await?;
        let client: &tokio_postgres::Client = object;
        let mut types = pages.bulk.types(client, scope).await?;
        types.retain(|info| info.in_picker);
        let (max_bytes, max_rows) = pages.bulk.limits(client).await?;
        let header = render(Header {
            title: Html::text("New Import"),
            subtitle: DESCRIPTION,
            actions: render(BackLink {
                href: INDEX,
                id: "import-new-back",
                title: "Back to imports",
                class: "",
            })?,
            ..Header::default()
        })?;
        let body = if types.is_empty() {
            Html::text("You cannot import any kind of record. Ask your administrator for the permission to create or import the records you need.")
        } else {
            let options: Vec<Choice> = types
                .iter()
                .map(|info| Choice::new(info.label.clone(), info.key))
                .collect();
            let chosen = types.iter().find(|info| info.key == self.record_type);
            if chosen.is_none() {
                self.record_type.clear();
            }
            let companies = if chosen.is_some_and(|info| info.company_scoped) {
                pages
                    .bulk
                    .import_companies(client, scope, &self.record_type)
                    .await?
            } else {
                Vec::new()
            };
            let mut fields = render(
                Combobox::new("import-record-type", "import[record_type]")
                    .label("Records")
                    .placeholder("Find a record type")
                    .options(options)
                    .value(self.record_type.clone())
                    .errors(self.error.iter().cloned().collect()),
            )?;
            let show_company = companies.len() > 1
                || (companies.len() == 1
                    && scope.current_company().is_some()
                    && scope.current_company() != Some(companies[0].id));
            if show_company {
                let desk = scope
                    .current_company()
                    .filter(|desk| companies.iter().any(|company| company.id == *desk))
                    .map(|id| id.get().to_string());
                let selected = if !self.company.is_empty()
                    && companies
                        .iter()
                        .any(|company| company.id.get().to_string() == self.company)
                {
                    Some(self.company.clone())
                } else if let Some(desk) = desk {
                    Some(desk)
                } else if companies.len() == 1 {
                    Some(companies[0].id.get().to_string())
                } else {
                    None
                };
                let mut company = Combobox::new("import-company", "import[company]")
                    .label("Company")
                    .placeholder("Find a company")
                    .options(
                        companies
                            .iter()
                            .map(|company| Choice::new(&company.name, company.id.get().to_string()))
                            .collect(),
                    );
                if let Some(selected) = selected {
                    company = company.value(selected);
                }
                fields.push(&render(company)?);
            }
            if let Some(info) = chosen {
                if info.supports_csv {
                    let href = format!("/imports/template?record_type={}", info.key);
                    fields.push(&render(ActionLink {
                        id: "import-csv-template",
                        icon: "arrow-down-tray",
                        title: "Download a CSV header template",
                        href: &href,
                        method: "",
                        body: Html::text("Download CSV template"),
                    })?);
                } else {
                    fields.push(&render(Alert {
                        kind: StatusKind::Info,
                        id: "import-jsonl-note",
                        class: "",
                        body: Html::text(
                            "This record type requires JSONL (one JSON object per line).",
                        ),
                    })?);
                }
            }
            fields.push(&render(
                self.uploads
                    .input(UPLOAD, "import-file")
                    .label("File (CSV or JSONL)")
                    .hint(format!(
                        "UTF-8 CSV with headers, or JSONL. Max {} and {max_rows} rows.",
                        crate::size(max_bytes)
                    )),
            )?);
            let form = Form {
                id: "import-new-form",
                event: "choose",
                change: true,
                class: "",
                body: fields,
                actions: render(Cluster {
                    parts: vec![render(Button {
                        variant: ButtonVariant::Primary,
                        id: "import-new-upload",
                        button_type: "submit",
                        working: "Uploading…",
                        body: Html::text("Upload"),
                        ..Button::default()
                    })?],
                })?,
            };
            form.submit_event("receive").map_err(|_| Error::Internal)?
        };
        let card = render(Card {
            id: "import-new-card",
            body,
            ..Card::default()
        })?;
        view("import-new", &self.flash, vec![header, card])
    }

    fn choose(&mut self, value: &serde_json::Value) -> Result<()> {
        let form = params::form_values_checked(value, "import", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        self.record_type = form.get("record_type").cloned().unwrap_or_default();
        self.company = form.get("company").cloned().unwrap_or_default();
        self.error = None;
        Ok(())
    }

    /// Opens the run for the chosen file; `Some(path)` to go on to it.
    async fn receive(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        value: &serde_json::Value,
    ) -> Result<Option<String>> {
        let form = params::form_values_checked(value, "import", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        self.record_type = form.get("record_type").cloned().unwrap_or_default();
        self.company = form.get("company").cloned().unwrap_or_default();
        self.error = None;
        self.flash = None;
        let Some(file) = self.uploads.consume(UPLOAD).into_iter().next() else {
            let refused = self.uploads.entries(UPLOAD).find_map(|entry| {
                let spec = self.uploads.spec(UPLOAD)?;
                entry.error.map(|error| error.message(spec))
            });
            self.flash = Some(match refused {
                Some(message) => (StatusKind::Error, message),
                None => (StatusKind::Info, "Choose a CSV or JSONL file first.".into()),
            });
            return Ok(None);
        };
        if self.record_type.is_empty() {
            self.error = Some("Choose what the rows are.".into());
            return Ok(None);
        }
        let format = if file.name.to_ascii_lowercase().ends_with(".jsonl")
            || file.name.to_ascii_lowercase().ends_with(".ndjson")
        {
            Format::Jsonl
        } else {
            Format::Csv
        };
        match self
            .pages
            .bulk
            .upload_raw(
                db,
                scope,
                UploadOptions {
                    record_type: &self.record_type,
                    format,
                    file_name: &file.name,
                    start_immediately: false,
                    dry_run: false,
                    duplicates: None,
                    source_key: None,
                    company: self.company.parse().ok(),
                },
                &file.bytes,
                None,
            )
            .await
        {
            Ok(Ok(run)) => Ok(Some(format!("/imports/{}", run.id))),
            Ok(Err(why)) => {
                self.flash = Some((StatusKind::Error, why));
                Ok(None)
            }
            Err(Error::NotFound) => {
                self.error = Some("Choose what the rows are.".into());
                Ok(None)
            }
            Err(Error::Forbidden) => {
                self.flash = Some((
                    StatusKind::Error,
                    "You do not have permission to import these records.".into(),
                ));
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

impl LiveState<Scope, Error> for Upload {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh | LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    let get = |key: &str| value.get(key).and_then(serde_json::Value::as_str);
                    match get("type").ok_or(Error::Invalid)? {
                        "choose" => self.choose(value)?,
                        "receive" => {
                            redirect = self.receive(request.db, request.scope, value).await?
                        }
                        "clear-flash" => dismiss(&mut self.flash, get("key")),
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self.render(request.db, request.scope).await?;
            let flash = redirect
                .as_ref()
                .map(|_| (StatusKind::Success, "File uploaded.".to_owned()));
            Ok(LiveBody {
                html,
                redirect,
                flash,
                ..LiveBody::default()
            })
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
