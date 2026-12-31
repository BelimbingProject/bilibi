use bilibi_party_ids::PersonId;
use serde::{Deserialize, Serialize};

/// Every contact record of one person: the surviving record and the records
/// merged into it. Merged contacts are one person, so a request, a hold and
/// every store work on the whole set. `base/privacy` works it out, saves it on
/// a request once it is sent for approval or approved, and puts it in the
/// [`Subject`](crate::Subject) and the grant; a store never looks merges up
/// itself.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct People {
    survivor: PersonId,
    merged: Vec<PersonId>,
}
impl People {
    /// `survivor` and the records merged into it (none for an unmerged one).
    pub fn new(survivor: PersonId, merged: impl IntoIterator<Item = PersonId>) -> Self {
        let mut merged: Vec<PersonId> = merged.into_iter().filter(|id| *id != survivor).collect();
        merged.sort_by_key(|id| id.get());
        merged.dedup();
        Self { survivor, merged }
    }
    /// The record the person reads as now. Never enough to find their data:
    /// use [`People::ids`] for that.
    pub fn survivor(&self) -> PersonId {
        self.survivor
    }
    /// The records merged into the survivor.
    pub fn merged(&self) -> &[PersonId] {
        &self.merged
    }
    /// Every ID, the survivor first: bind it to `person_id=ANY($n)`.
    pub fn ids(&self) -> Vec<i64> {
        std::iter::once(&self.survivor)
            .chain(&self.merged)
            .map(|id| id.get())
            .collect()
    }
    /// [`People::ids`] as text, for a column that keeps a person ID as text.
    pub fn keys(&self) -> Vec<String> {
        self.ids().iter().map(i64::to_string).collect()
    }
}
