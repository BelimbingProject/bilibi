//! The picker offers each available column once, under the page's own
//! label when a built-in or record field also has a catalog path.
use super::{flex_column, lens, Catalog, PageColumns, MAX_COLUMNS};

impl PageColumns {
    pub(super) fn root(&self) -> Option<(&Catalog, &crate::Table)> {
        let catalog = self.catalog.as_ref()?;
        Some((catalog, catalog.table(&self.table)?))
    }

    pub(super) fn refresh_picker(&mut self) {
        let Some(catalog) = &self.catalog else {
            self.suggestions.clear();
            return;
        };
        let mut taken: Vec<_> = self
            .columns
            .iter()
            .map(|column| column.spec.as_str())
            .collect();
        let mut choices: Vec<_> = self
            .builtins
            .iter()
            .filter(|builtin| {
                !taken.contains(&builtin.id.as_str()) && self.builtin_allowed(catalog, builtin)
            })
            .map(flex_column)
            .collect();

        // Never offer a page slot again under its catalog key.
        for builtin in &self.builtins {
            taken.push(&builtin.id);
            if let Some(path) = self.builtin_field(builtin).and_then(|field| field.column) {
                taken.push(path);
            }
        }
        if let Some(root) = catalog
            .table(&self.table)
            .filter(|_| self.extras.len() < MAX_COLUMNS)
        {
            let offer = |column: crate::Column| {
                let worn = lens::normalize(self.view.lens(&column.spec), &column);
                lens::flex_column(&column, worn)
            };
            // Put removed defaults and detail fields ahead of the wider catalog.
            for spec in self
                .defaults
                .iter()
                .map(String::as_str)
                .chain(self.record_fields.iter().filter_map(|field| field.column))
            {
                if !taken.contains(&spec) {
                    if let Ok(column) = catalog.resolve(root, spec) {
                        choices.push(offer(column));
                        taken.push(spec);
                    }
                }
            }
            choices.extend(catalog.candidates(root, &taken).map(offer));
        }
        let shown: Vec<_> = self.columns.iter().map(|column| &column.spec).collect();
        choices.extend(
            self.offered()
                .into_iter()
                .filter(|column| !shown.contains(&&column.spec)),
        );
        self.suggestions = choices;
    }
}
