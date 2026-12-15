//! Column offers and typed selection share the loaded page's scoped catalog.
use super::{flex_column, lens, BuiltinColumn, Catalog, FlexColumn, PageColumns, MAX_COLUMNS};

impl PageColumns {
    /// A removed built-in comes first, by its label: it is the page's own
    /// column, and the catalog may hold nothing by that name to bring it back.
    pub(super) fn suggest(&mut self, text: &str) {
        let shown: Vec<String> = if self.view.columns.is_empty() {
            self.catalog.as_ref().map_or_else(
                || self.defaults.clone(),
                |catalog| self.default_ids(catalog),
            )
        } else {
            self.view.columns.clone()
        };
        let mut suggestions: Vec<FlexColumn> = self
            .removed_builtins(&shown, text)
            .into_iter()
            .map(flex_column)
            .collect();
        // A catalog field the page draws itself is the page's column, shown
        // or removed, so the catalog never offers it a second time under its id.
        let mut taken: Vec<&str> = shown.iter().map(String::as_str).collect();
        for builtin in &self.builtins {
            if !taken.contains(&builtin.id.as_str()) {
                taken.push(&builtin.id);
            }
        }
        for builtin in &self.builtins {
            if let Some(path) = self.builtin_field(builtin).and_then(|field| field.column) {
                if !taken.contains(&path) {
                    taken.push(path);
                }
            }
        }
        if let Some((catalog, root)) = self.root().filter(|_| self.extras.len() < MAX_COLUMNS) {
            // A removed default is a page column even when Grid projects it.
            // Offer it before the wider catalog so a common label such as
            // "company" cannot bury it under dozens of related fields.
            let wanted = text.to_lowercase();
            for spec in self
                .defaults
                .iter()
                .map(String::as_str)
                .chain(self.record_fields.iter().filter_map(|f| f.column))
            {
                if taken.contains(&spec) {
                    continue;
                }
                if let Ok(column) = catalog.resolve(root, spec) {
                    if column.label.to_lowercase().contains(&wanted)
                        || spec.contains(&wanted)
                        || self.record_fields.iter().any(|f| {
                            f.column == Some(spec) && f.label.to_lowercase().contains(&wanted)
                        })
                    {
                        let worn = lens::normalize(self.view.lens(spec), &column);
                        suggestions.push(lens::flex_column(&column, worn));
                        taken.push(spec);
                    }
                }
            }
            let offer = |column: crate::Column| {
                let worn = lens::normalize(self.view.lens(&column.spec), &column);
                lens::flex_column(&column, worn)
            };
            if text.is_empty() {
                suggestions.extend(catalog.candidates(root, &taken).map(offer));
            } else {
                suggestions.extend(
                    catalog
                        .suggest(root, text, &taken, 0)
                        .into_iter()
                        .map(offer),
                );
            }
        }
        self.add_query = text.into();
        self.suggestions = suggestions;
        self.label_record_columns();
    }

    pub(super) fn root(&self) -> Option<(&Catalog, &crate::Table)> {
        let catalog = self.catalog.as_ref()?;
        Some((catalog, catalog.table(&self.table)?))
    }

    fn removed_builtins(&self, shown: &[String], text: &str) -> Vec<&BuiltinColumn> {
        let wanted = text.to_lowercase();
        self.builtins
            .iter()
            .filter(|builtin| {
                !shown.contains(&builtin.id)
                    && self
                        .catalog
                        .as_ref()
                        .is_none_or(|catalog| self.builtin_allowed(catalog, builtin))
                    && (self
                        .builtin_word(builtin)
                        .as_deref()
                        .unwrap_or(&builtin.label)
                        .to_lowercase()
                        .contains(&wanted)
                        || builtin.id.contains(&wanted))
            })
            .collect()
    }

    /// What was typed and submitted: a removed built-in named by its label or
    /// id, a spec the catalog resolves, or the first thing the box would offer.
    pub(super) fn resolve_typed(&mut self, text: &str) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        let wanted = text.to_lowercase();
        let shown = self.view.columns.clone();
        if let Some(builtin) = self.removed_builtins(&shown, text).into_iter().find(|b| {
            self.builtin_word(b)
                .as_deref()
                .unwrap_or(&b.label)
                .to_lowercase()
                == wanted
                || b.id == wanted
        }) {
            return Some(builtin.id.clone());
        }
        if let Some(column) = self
            .root()
            .and_then(|(catalog, root)| catalog.resolve(root, text).ok())
        {
            return Some(column.spec);
        }
        self.suggest(text);
        self.suggestions.first().map(|first| first.spec.clone())
    }
}
