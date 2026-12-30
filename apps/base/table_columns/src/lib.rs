//! Every column of a list's database table, offered in the table tab.
//!
//! The database is the source of truth: a list names its table once with
//! [`table_columns!`], and [`TableColumns::load`] reads the table's columns
//! from PostgreSQL's own catalog, offers each one the list does not draw and
//! loads the ones a person added, for exactly the rows on the page. A column
//! a later migration adds appears without touching the page.
//!
//! Columns of linked records (the sender's contact, the company's country)
//! come from Base Grid through [`Relations`], under the reader's own grants on
//! that record. See the README for what is left out and why.
mod cells;
mod declaration;
mod display;
mod relations;
mod schema;
mod sensitive;
mod table;

pub use cells::{date_cell, instant_cell};
pub use declaration::{composite, declared, Declared, TableColumns, TABLES};
pub use relations::{
    record_names, Access, Described, Linked, LinkedCells, LinkedRead, NameSource, OwnedTable,
    Reference, Relations, RelationsProvider, OWNED, RELATIONS,
};
pub use sensitive::{Mask, SensitiveColumns};
pub use table::{Coverage, Offers};

#[doc(hidden)]
pub use bilibi_module_registry::{Contribution, Provenance};
#[doc(hidden)]
pub use inventory;

inventory::submit! { bilibi_module_registry::Consumer::new::<Declared>(TABLES, "base/table_columns", declaration::validate) }
inventory::submit! { bilibi_module_registry::Consumer::new::<RelationsProvider>(RELATIONS, "base/table_columns", relations::validate_provider) }
inventory::submit! { bilibi_module_registry::Consumer::new::<OwnedTable>(OWNED, "base/table_columns", relations::validate_owned) }
inventory::submit! {
    bilibi_module_registry::Module {
        id: "base/table_columns", layer: bilibi_module_registry::Layer::Base,
        dependencies: &["base/audit", "base/database", "base/datetime", "base/locale", "base/tenancy", "base/ui"],
        migrations: &[], services: &[],
    }
}
inventory::submit! {
    bilibi_module_registry::Ready {
        module: "base/table_columns",
        check: |services| {
            display::bind(
                services.get::<bilibi_locale::Locales>("base/locale.locales")?,
                services.get::<bilibi_datetime::DisplayPolicy>("base/datetime.display")?,
            );
            Ok(())
        },
    }
}
