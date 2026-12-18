//! The record picker of Place a legal hold: it searches, through Base
//! Records, every kind of record a mounted personal-data store declares, so
//! one record is chosen by name rather than typed as a kind and an ID.
use bilibi_database::{Db, Error, Result};
use bilibi_records::{Hit, Records, Reference, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::RecordPicker;
use serde_json::Value;

/// The record a dialog's picker offers and holds. The page keeps the choice
/// and its name; the hold contract still proves a contact record on save.
#[derive(Default)]
pub(crate) struct RecordChoice {
    /// The search text; its hits are read when it changes.
    query: String,
    hits: Vec<Hit>,
    chosen: Option<Resolved>,
}
impl RecordChoice {
    /// Searches the records of `kinds` when the typed text changed.
    pub(crate) async fn search(
        &mut self,
        records: &Records,
        db: &mut Db,
        scope: &Scope,
        kinds: &[&str],
        query: &str,
    ) -> Result<()> {
        if query == self.query {
            return Ok(());
        }
        self.query = query.to_owned();
        self.hits = if self.query.trim().is_empty() {
            Vec::new()
        } else {
            records
                .search(db, scope, kinds, &self.query)
                .await?
                .into_iter()
                .filter(|hit| record_id(&hit.id).is_some())
                .collect()
        };
        Ok(())
    }
    /// Keeps the record a hit raised (`record=<kind>:<id>`), named as the
    /// reader may see it; a kind outside `kinds`, or a record the reader
    /// cannot see, is not chosen.
    pub(crate) async fn pick(
        &mut self,
        records: &Records,
        db: &mut Db,
        scope: &Scope,
        kinds: &[&str],
        value: &Value,
    ) -> Result<()> {
        let (kind, id) = value
            .get("record")
            .and_then(Value::as_str)
            .and_then(|record| record.split_once(':'))
            .filter(|(kind, id)| kinds.contains(kind) && record_id(id).is_some())
            .ok_or(Error::Invalid)?;
        let resolved = records
            .resolve(db, scope, &[Reference::new(kind, id)])
            .await?
            .into_iter()
            .next()
            .filter(|resolved| resolved.label.is_some() && record_id(&resolved.id).is_some());
        if resolved.is_some() {
            self.chosen = resolved;
            self.query.clear();
            self.hits.clear();
        }
        Ok(())
    }
    pub(crate) fn is_chosen(&self) -> bool {
        self.chosen.is_some()
    }
    /// Drops the choice, so the picker searches again.
    pub(crate) fn clear(&mut self) {
        self.chosen = None;
    }
    /// The chosen record's kind and ID, as a hold names it.
    pub(crate) fn target(&self) -> Option<(String, i64)> {
        let chosen = self.chosen.as_ref()?;
        Some((chosen.reference.kind.clone(), record_id(&chosen.id)?))
    }
    /// The required Record picker, posting nothing the page trusts.
    pub(crate) fn picker(
        &self,
        records: &Records,
        id: &str,
        form: &str,
        events: (&str, &str),
        errors: Vec<String>,
    ) -> RecordPicker {
        let selected = self.chosen.as_ref().map(|chosen| {
            (
                format!("{}:{}", chosen.reference.kind, chosen.id),
                chosen.pill(format!("{id}-pill"), false),
            )
        });
        RecordPicker::new(
            id,
            form,
            "record",
            "Record",
            &self.query,
            &records.picker_hits(&self.hits),
            selected
                .as_ref()
                .map(|(value, pill)| (value.as_str(), pill.clone())),
            events,
            errors,
        )
        .hint("Search by name, such as a contact or a company.")
        .required()
    }
}

/// A hold names a record by a positive whole-number ID.
fn record_id(id: &str) -> Option<i64> {
    id.parse().ok().filter(|id| *id > 0)
}
