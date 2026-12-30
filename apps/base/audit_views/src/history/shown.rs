//! What one change shows this reader: which record of the page it is to, and
//! the fields left once the page's own rules are applied.
use super::source::Listed;
use crate::diff;
use bilibi_audit::MutationEntry;
use serde_json::{Map, Value};

/// The kind every setting is written under.
pub(super) const SETTINGS: &str = "base/settings";
/// Fields every record carries for the program, not for a reader.
const BOOKKEEPING: [&str; 5] = ["id", "tenant_id", "version", "created_at", "updated_at"];

/// One set of records among a page's kinds: the changes of `kind` that hold
/// `filter` (all of them without one), headed by `title` and the values of
/// the `name` fields.
#[derive(Clone)]
pub(super) struct RecordSet {
    pub kind: String,
    pub title: String,
    pub name: Vec<String>,
    /// The one record of the kind, for a kind whose values do not name it.
    pub id: Option<String>,
    pub filter: Map<String, Value>,
    /// An added row shows its values open.
    pub overrides: bool,
    /// Each row replaces a default, so the first one is "Set".
    pub replaces_default: bool,
    /// The page declared it; another module's rows keep their hidden fields.
    pub own: bool,
}

impl RecordSet {
    fn holds(&self, entry: &MutationEntry) -> bool {
        self.kind == entry.auditable_type
            && self.id.as_ref().is_none_or(|id| *id == entry.auditable_id)
            && (self.filter.is_empty()
                || [&entry.old_values, &entry.new_values].iter().any(|values| {
                    self.filter
                        .iter()
                        .all(|(field, value)| values.get(field) == Some(value))
                }))
    }

    /// Whether the entry's heading already says `field` of an added or removed
    /// row: what picks the set is the same for all of its rows.
    fn says(&self, field: &str) -> bool {
        self.filter.contains_key(field)
            || (self.overrides && self.name.iter().any(|name| name == field))
            || (self.kind == SETTINGS
                && matches!(field, "key" | "scope" | "scope_id" | "is_encrypted"))
    }
}

impl From<bilibi_authz::history::TrailSet> for RecordSet {
    fn from(set: bilibi_authz::history::TrailSet) -> Self {
        let setting = set.kind == SETTINGS;
        Self {
            overrides: set.overrides || setting,
            replaces_default: set.replaces_default || setting,
            kind: set.kind,
            title: set.title,
            name: set.name,
            id: set.id,
            filter: set.filter,
            own: true,
        }
    }
}

/// One entry of the panel.
pub(super) struct Shown {
    pub entry: MutationEntry,
    set: Option<usize>,
    /// The set's title and the values that name the record, for a heading.
    pub title: Option<(String, Vec<(String, Value)>)>,
    pub overrides: bool,
    pub replaces_default: bool,
}

/// Runs `edit` on each record in `values`: one, or a list's rows.
fn each_record(values: &mut Value, edit: &mut dyn FnMut(&mut Map<String, Value>)) {
    match values {
        Value::Object(fields) => edit(fields),
        Value::Array(rows) => {
            for row in rows {
                each_record(row, edit);
            }
        }
        _ => {}
    }
}
fn edit(entry: &mut MutationEntry, edit: &mut dyn FnMut(&mut Map<String, Value>)) {
    each_record(&mut entry.old_values, edit);
    each_record(&mut entry.new_values, edit);
}

/// A creation or deletion has nothing to say about a field that holds nothing.
/// An empty `company_ids` means all companies, so it stays.
fn drop_blank(fields: &mut Map<String, Value>) {
    fields.retain(|field, value| match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty() || field == "company_ids",
        Value::Object(inner) => {
            drop_blank(inner);
            true
        }
        _ => true,
    });
}

impl Listed {
    /// The change as this page shows it, or `None` when nothing in it is for
    /// the reader: a save that changed nothing, or only what the page hides.
    /// The set is told from the change as recorded, so a hidden field still
    /// finds its record.
    pub(super) fn shown(&self, mut entry: MutationEntry) -> Option<Shown> {
        let own_record = self.record.as_ref().is_some_and(|(kinds, id)| {
            *id == entry.auditable_id && kinds.contains(&entry.auditable_type)
        });
        let set = (!own_record)
            .then(|| self.sets.iter().position(|set| set.holds(&entry)))
            .flatten();
        let own =
            self.own.contains(&entry.auditable_type) && set.is_none_or(|set| self.sets[set].own);
        let mut hidden = false;
        let mut left = false;
        edit(&mut entry, &mut |fields| {
            if own {
                for field in &self.hidden {
                    hidden |= fields.remove(field).is_some();
                }
            }
            left |= !fields.is_empty();
            for field in BOOKKEEPING {
                fields.remove(field);
            }
        });
        if entry.event == "updated" {
            if diff::changed_fields(&entry).is_empty() {
                return None;
            }
        } else if hidden && !left {
            return None;
        }
        Some(Shown {
            entry,
            set,
            title: None,
            overrides: false,
            replaces_default: false,
        })
    }

    /// One entry per save and record, each with what its heading says. `rows`
    /// are newest first and already withheld for this reader.
    pub(super) fn by_save(&self, rows: Vec<Shown>) -> Vec<Shown> {
        let mut saves: Vec<Shown> = Vec::with_capacity(rows.len());
        for row in rows {
            match saves
                .iter_mut()
                .find(|save| super::entry::same_save(&save.entry, &row.entry))
            {
                Some(save) => {
                    save.set = save.set.or(row.set);
                    super::entry::add_earlier(&mut save.entry, row.entry);
                }
                None => saves.push(row),
            }
        }
        // A field one save changed and changed back is no change.
        saves.retain(|save| {
            save.entry.event != "updated" || !diff::changed_fields(&save.entry).is_empty()
        });
        for save in &mut saves {
            let set = save.set.map(|set| &self.sets[set]);
            let entry = &mut save.entry;
            if let Some(set) = set {
                let named = set
                    .name
                    .iter()
                    .filter_map(|field| {
                        let value = entry
                            .new_values
                            .get(field)
                            .or_else(|| entry.old_values.get(field))?;
                        Some((field.clone(), value.clone()))
                    })
                    .collect();
                save.title = Some((set.title.clone(), named));
                save.overrides = set.overrides;
                save.replaces_default = set.replaces_default;
            }
            if entry.event != "updated" {
                edit(entry, &mut |fields| {
                    fields.retain(|field, _| !set.is_some_and(|set| set.says(field)));
                    drop_blank(fields);
                });
            }
        }
        saves
    }
}
