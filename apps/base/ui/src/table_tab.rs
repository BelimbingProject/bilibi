//! The "Customize table" tab of [`FlexTable`]: which columns its first section
//! lists and in what order, and which linked columns its second section adds.
//!
//! The arrangement a list remembers is the order of the columns it shows. A
//! hidden column has no place in it, so [`ColumnOrder`] keeps one for as long
//! as the page is open: a column switched off stays where it was, and comes
//! back there.
use crate::flex_table::{FlexColumn, FlexTable};
use crate::list_state::SortDir;
use std::collections::{BTreeMap, BTreeSet};

/// A row of the Columns section.
pub struct TabColumn<'t> {
    pub column: &'t FlexColumn,
    pub shown: bool,
    /// The switch may be used: not for a fixed column, and not for the last
    /// one the table shows.
    pub switchable: bool,
}

impl TabColumn<'_> {
    /// The op its switch raises.
    pub fn op(&self) -> &'static str {
        if self.shown {
            "remove"
        } else {
            "add"
        }
    }
}

impl FlexColumn {
    /// The links walked to reach this column, as `(key, name)`, outermost
    /// first; empty for a column of the list's own record. A count ends at its
    /// link, every other path in a field.
    pub fn links(&self) -> Vec<(&str, &str)> {
        let names: Vec<&str> = self.label.split(" › ").collect();
        let path = self.spec.split(':').next().unwrap_or_default();
        let mut keys: Vec<&str> = path.split('.').collect();
        if !self.spec.ends_with(":count") {
            keys.pop();
        }
        keys.into_iter()
            .zip(names[..names.len() - 1].iter().copied())
            .collect()
    }

    /// Whether the column is read from another record.
    pub fn linked(&self) -> bool {
        !self.links().is_empty()
    }
}

impl FlexTable<'_> {
    /// The Columns section: every column the table shows, and every other one
    /// of the record's own, switched off.
    pub fn tab_columns(&self) -> Vec<TabColumn<'_>> {
        let shown: BTreeMap<&str, &FlexColumn> =
            self.columns.iter().map(|c| (c.spec.as_str(), c)).collect();
        let hidden: BTreeMap<&str, &FlexColumn> = self
            .suggestions
            .iter()
            .map(|c| (c.spec.as_str(), c))
            .collect();
        self.tab_order()
            .into_iter()
            .filter_map(|spec| {
                let on = shown.get(spec);
                let column = on.or_else(|| hidden.get(spec))?;
                Some(TabColumn {
                    column,
                    shown: on.is_some(),
                    switchable: column.removable && (on.is_none() || self.columns.len() > 1),
                })
            })
            .collect()
    }

    /// What a view saved from this table is called: its filters, then its sort
    /// ("Bug · By Submitted ↓"). `None` when the page never said how it is
    /// filtered ([`Self::filtered`]), which leaves the name to the address.
    pub fn view_name(&self) -> Option<String> {
        let sort = self.sort_by.and_then(|key| {
            let all = self.columns.iter().chain(&self.suggestions);
            let column = all
                .filter(|column| !column.linked())
                .find(|column| column.sort_key.as_deref().unwrap_or(&column.spec) == key)?;
            Some(sort_words(&column.label, self.sort_dir))
        });
        Some(view_name(self.filters.as_deref()?, sort))
    }

    fn tab_order(&self) -> Vec<&str> {
        let own = self.suggestions.iter().filter(|column| !column.linked());
        let mut seen = BTreeSet::new();
        self.order
            .iter()
            .map(String::as_str)
            .chain(self.columns.iter().chain(own).map(|c| c.spec.as_str()))
            .filter(|spec| seen.insert(*spec))
            .collect()
    }

    /// The linked columns still to add, as `[spec, label]` JSON: names and
    /// keys only, since a catalog can reach thousands of fields. Empty when
    /// there is none.
    pub fn linked_choices(&self) -> String {
        let listed: BTreeSet<&str> = self.tab_order().into_iter().collect();
        let choices: Vec<_> = self
            .suggestions
            .iter()
            .filter(|column| column.linked() && !listed.contains(column.spec.as_str()))
            .map(|column| (&column.spec, &column.label))
            .collect();
        if choices.is_empty() {
            return String::new();
        }
        serde_json::to_string(&choices).expect("column names are strings")
    }
}

/// "By Submitted ↓".
pub fn sort_words(column: &str, dir: Option<SortDir>) -> String {
    let arrow = if dir == Some(SortDir::Desc) {
        '↓'
    } else {
        '↑'
    };
    format!("By {column} {arrow}")
}

/// A saved view's name from the words of its filters and its sort.
pub fn view_name(filters: &[String], sort: Option<String>) -> String {
    let words: Vec<&str> = filters
        .iter()
        .map(String::as_str)
        .chain(sort.as_deref())
        .collect();
    if words.is_empty() {
        "All records".into()
    } else {
        words.join(" · ")
    }
}

/// The places of a list's columns in the tab, hidden ones included, while the
/// page is open.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ColumnOrder(Vec<String>);

impl ColumnOrder {
    /// Every column in the tab's order. `shown` keeps its own order; a hidden
    /// column follows the one it last stood behind, then the one it follows in
    /// `defaults`; the rest of `own` comes last.
    pub fn specs(&self, defaults: &[String], own: &[String], shown: &[String]) -> Vec<String> {
        let mut order = shown.to_vec();
        for places in [self.0.as_slice(), defaults] {
            for (index, spec) in places.iter().enumerate() {
                if order.contains(spec) {
                    continue;
                }
                let before = index.checked_sub(1).map(|previous| &places[previous]);
                let at = before.and_then(|b| order.iter().position(|known| known == b));
                order.insert(at.map_or(0, |at| at + 1), spec.clone());
            }
        }
        for spec in own {
            if !order.contains(spec) {
                order.push(spec.clone());
            }
        }
        order
    }

    /// Applies an `add`, `remove` or `move` op to `order` (from
    /// [`Self::specs`]) and to the columns `shown`; false when it changes
    /// neither. `before` is the column a moved one lands in front of, or the
    /// end. The last shown column stays.
    pub fn apply(
        &mut self,
        mut order: Vec<String>,
        shown: &mut Vec<String>,
        op: &str,
        spec: &str,
        before: &str,
    ) -> bool {
        let on = shown.iter().any(|known| known == spec);
        match op {
            "add" if !on && !spec.is_empty() => {
                if !order.iter().any(|known| known == spec) {
                    order.push(spec.into());
                }
                shown.push(spec.into());
            }
            "remove" if on && shown.len() > 1 => shown.retain(|known| known != spec),
            "move" if spec != before && order.iter().any(|known| known == spec) => {
                order.retain(|known| known != spec);
                let at = order.iter().position(|known| known == before);
                order.insert(at.unwrap_or(order.len()), spec.into());
            }
            _ => return false,
        }
        *shown = order
            .iter()
            .filter(|known| shown.contains(known))
            .cloned()
            .collect();
        self.0 = order;
        true
    }

    /// Back to the page's own order.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}
