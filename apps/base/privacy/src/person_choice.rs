//! The person picker of the Personal data dialogs (New request, Place a
//! legal hold): it searches Contacts by name or email through Base Records,
//! so a person is chosen by name rather than typed as an ID.
use bilibi_database::{Db, Error, Result};
use bilibi_records::{Records, Reference};
use bilibi_tenancy::Scope;
use bilibi_ui::{NamedKind, RecordPicker};
use serde_json::Value;

/// Contacts as the request and hold dialogs' pickers name them.
const PERSON: NamedKind<'static> = NamedKind {
    kind: "core/person",
    prefix: "person",
    label: "Contact",
    page: Some("/contacts"),
};
/// The Base Records kind of a contact, which the person picker searches.
const PERSON_RECORD: &str = "person";
/// The person a dialog's picker offers and holds. The page keeps the choice
/// and its name; the contract still proves the person on save.
#[derive(Default)]
pub(crate) struct PersonChoice {
    /// The search text; its hits are read when it changes.
    query: String,
    hits: Vec<(i64, String)>,
    chosen: Option<(i64, String)>,
}
impl PersonChoice {
    /// Searches Contacts by name or email when the typed text changed.
    pub(crate) async fn search(
        &mut self,
        records: &Records,
        db: &mut Db,
        scope: &Scope,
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
                .search(db, scope, &[PERSON_RECORD], &self.query)
                .await?
                .into_iter()
                .filter_map(|hit| Some((hit.id.parse().ok()?, hit.label)))
                .collect()
        };
        Ok(())
    }
    /// Keeps the person a hit raised (`record=person:<id>`), named as the
    /// reader may see them; one the reader cannot see is not chosen.
    pub(crate) async fn pick(
        &mut self,
        records: &Records,
        db: &mut Db,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        let id = value
            .get("record")
            .and_then(Value::as_str)
            .and_then(|record| PERSON.picked(record))
            .ok_or(Error::Invalid)?;
        let name = match self.hits.iter().find(|(hit, _)| *hit == id) {
            Some((_, name)) => Some(name.clone()),
            None => records
                .resolve(db, scope, &[Reference::new(PERSON_RECORD, id.to_string())])
                .await?
                .into_iter()
                .next()
                .and_then(|resolved| resolved.label),
        };
        if let Some(name) = name {
            self.chosen = Some((id, name));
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
    pub(crate) fn id(&self) -> Option<i64> {
        self.chosen.as_ref().map(|(id, _)| *id)
    }
    /// The required Person picker, posting nothing the page trusts.
    pub(crate) fn picker(
        &self,
        id: &str,
        form: &str,
        events: (&str, &str),
        errors: Vec<String>,
    ) -> RecordPicker {
        RecordPicker::named(
            PERSON,
            id,
            form,
            "person_id",
            "Person",
            &self.query,
            &self.hits,
            self.chosen.as_ref().map(|(id, name)| (*id, name.as_str())),
            events,
            errors,
        )
        .required()
    }
}
