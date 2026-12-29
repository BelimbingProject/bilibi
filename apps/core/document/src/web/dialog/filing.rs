//! Fields shared by Add document and New document.
use super::{render, Pages, State, FORM, LIMIT};
use crate::{Reference, Source, RECORD};
use bilibi_database::{Db, Error, Result};
use bilibi_records::Resolved;
use bilibi_tenancy::Scope;
use bilibi_ui::{params, Html, InputKind, RecordPicker};
use serde_json::{json, Value};

/// Both forms keep a panel's record fixed or let the reader choose one.
#[derive(Default)]
pub(super) struct Related {
    fixed: Option<Resolved>,
    chosen: Option<Resolved>,
    query: String,
    hits: Vec<bilibi_ui::PickerHit>,
}
impl Related {
    pub(super) fn new(fixed: Option<Resolved>) -> Self {
        Self {
            fixed,
            ..Self::default()
        }
    }

    pub(super) async fn event(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        name: &str,
        value: &Value,
    ) -> Result<()> {
        if self.fixed.is_some() {
            return Ok(());
        }
        match name {
            "pick_related" => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                self.chosen = pages
                    .records
                    .resolve(db, scope, &[Reference::new(kind, id)])
                    .await?
                    .into_iter()
                    .next();
            }
            "clear_related" => {
                self.chosen = None;
            }
            _ => return Err(Error::Invalid),
        }
        self.hits.clear();
        self.query.clear();
        Ok(())
    }

    pub(super) async fn search(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        if self.fixed.is_some() || self.chosen.is_some() {
            return Ok(());
        }
        let form = params::form_values_checked(value, FORM, LIMIT).map_err(Error::refused)?;
        let query: String = form
            .get("related_search")
            .map_or("", String::as_str)
            .chars()
            .take(100)
            .collect();
        if query == self.query {
            return Ok(());
        }
        self.hits = if query.trim().is_empty() {
            Vec::new()
        } else {
            let kinds: Vec<&str> = pages
                .records
                .kinds()
                .map(|kind| kind.key)
                .filter(|key| *key != RECORD)
                .take(bilibi_records::MAX_SEARCH_KINDS)
                .collect();
            let hits = pages.records.search(db, scope, &kinds, &query).await?;
            pages.records.picker_hits(&hits)
        };
        self.query = query;
        Ok(())
    }

    pub(super) fn put(&self, input: &mut Value) {
        if let Some(related) = self.fixed.as_ref().or(self.chosen.as_ref()) {
            input["related"] = json!([{"kind": related.reference.kind, "id": related.id}]);
        }
    }
}

impl State {
    pub(super) fn filing_fields(
        &self,
        words: &bilibi_grid::RecordWords,
        prefix: &str,
        source: Source,
        related: &Related,
        framed: bool,
    ) -> Result<Html> {
        let name = self
            .field(words, "documents", prefix, "name", "Name")
            .attr("maxlength", "255");
        let mut details = render(match source {
            Source::Internal => name.hint("Leave blank to use the file name."),
            Source::External => name.hint("Enter a name for the link."),
        })?;
        details.push(&render(
            self.field(words, "documents", prefix, "expires_on", "Expires")
                .kind(InputKind::Date),
        )?);
        match &related.fixed {
            Some(fixed) => {
                details.push(&Html::text("Related to "));
                details.push(&render(
                    fixed.pill(format!("{prefix}-related-pill"), framed),
                )?);
            }
            None => {
                let selected = related.chosen.as_ref().map(|r| {
                    (
                        format!("{}:{}", r.reference.kind, r.id),
                        r.pill(format!("{prefix}-related-pill"), framed),
                    )
                });
                details.push(&render(RecordPicker::new(
                    &format!("{prefix}-related"),
                    FORM,
                    "related",
                    "Related to",
                    &related.query,
                    &related.hits,
                    selected
                        .as_ref()
                        .map(|(value, pill)| (value.as_str(), pill.clone())),
                    ("pick_related", "clear_related"),
                    self.sentences(words, "related"),
                ))?);
            }
        }
        Ok(details)
    }
}
