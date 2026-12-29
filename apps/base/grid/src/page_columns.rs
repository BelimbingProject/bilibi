//! Walked columns for a list page that already has rows of its own.
//!
//! A list page keeps its query, filters, sort and pagination, and declares
//! the columns it draws itself as built-ins. This state adds everything the
//! grid brings on top: columns a person walks to through the catalog (added,
//! removed, reordered and read through lenses), the zoom from compact to
//! normal rows, and the comparison date of a change-since lens. The page's
//! rows stay the rows; the walked columns are projected for exactly those
//! rows with [`crate::project_lenses`].
//!
//! The page holds one [`PageColumns`] in its live state and:
//!
//! 1. builds it at mount with [`PageColumns::mount`] from the
//!    [`PageViews`] service and its built-in columns;
//! 2. reads `cols`, `lens`, `z` and `since` from the URL with
//!    [`PageColumns::from_params`] on render, mount and every params update,
//!    and merges [`PageColumns::params`] into the query it returns;
//! 3. after paging its own rows, calls [`PageColumns::load`] with their keys;
//! 4. renders [`PageColumns::flex_table`] over [`PageColumns::rows`], filling
//!    a slot per built-in id;
//! 5. delegates its `grid` event to [`PageColumns::handle`]; after a
//!    [`Outcome::Patch`] it loads again and returns the merged query.
//!
//! What a person arranges is remembered for their account and this page
//! ([`PageViews`]): `handle` keeps it on every change, and an address that
//! says nothing about columns, lenses or zoom opens the page the way the
//! account left it. An address that carries any of them wins, so a shared
//! link shows what its sender saw and changes nobody's memory until the
//! reader arranges something. What was kept is read each time the address
//! says nothing, never from a copy held in the page: a copy goes stale the
//! moment the account arranges something.
//!
//! A column a person removed can always come back: the table tab
//! offers the page's removed built-ins by their label beside the catalog's
//! columns, and the reset op returns the page to its own columns and rows
//! and forgets what was kept.
//!
//! A page whose table is not in the account's catalog still works: the
//! built-ins render and the table tab offers only the page's removed
//! built-ins and its database table's columns
//! ([`PageColumns::with_database`]). A spec the fresh catalog refuses (a field an operator restricted
//! since, a table the account lost) is pruned from what is shown and from the
//! address, and leaves the account's memory on the next arrangement.
use bilibi_database::Db;
mod picker;
mod views;
use crate::page_views::PageViews;
use crate::view::View;
use crate::{lens, Catalog, Column, Lens, Lenses, Stats, MAX_COLUMNS};
use bilibi_database::{Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_table_columns::{composite, Offers, TableColumns};
use bilibi_tenancy::Scope;
use bilibi_ui::flex_table::{step_zoom, Cost, FlexColumn, FlexRow, FlexTable, RowMode};
use bilibi_ui::list_columns::{flex_column, BuiltinColumn};
use bilibi_ui::list_state::SpecError;
use bilibi_ui::ColumnOrder;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// What one `grid` op did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Load the rows again and patch the URL with [`PageColumns::params`].
    Patch,
    /// Only the on-screen state changed, for example the saved views bar.
    Update,
    /// A built-in column's sort, by the sort key the page declared; the page's
    /// own list state orders the rows.
    Sort(String),
    Noop,
}

/// A column the view keeps: the page's own, or one walked through the catalog.
enum Kept {
    Builtin(usize),
    /// One of the page's database table ([`PageColumns::with_database`]).
    Offered(Box<FlexColumn>),
    Walked(Box<Column>),
}

pub struct PageColumns {
    views: Arc<PageViews>,
    page: String,
    table: String,
    builtins: Vec<BuiltinColumn>,
    mounted: usize,
    defaults: Vec<String>,
    record_fields: Vec<bilibi_ui::RecordField>,
    view: View,
    catalog: Option<Catalog>,
    /// The walked columns shown, resolved by the last load.
    extras: Vec<Column>,
    /// The columns as the FlexTable takes them, built-ins and walked, in order.
    pub columns: Vec<FlexColumn>,
    /// One row per key the page loaded, carrying the walked columns' cells; a
    /// built-in column is drawn by the page's own slot.
    pub rows: Vec<FlexRow>,
    pub cost: Option<Cost>,
    since: String,
    browser_zone: Option<String>,
    pub suggestions: Vec<FlexColumn>,
    order: ColumnOrder,
    scalar_sorts: BTreeMap<String, String>,
    saved: views::Saved,
    named_views: bool,
    explicit: bool,
    database: Option<&'static TableColumns>,
    offers: Option<Offers>,
    /// What the stored key holds before the row's own ([`Self::under`]).
    under: Vec<String>,
}

pub struct ViewCaller<'a> {
    pub contracts: &'a bilibi_agent_api::page::PageContracts,
    pub credential: &'a str,
    pub service: &'static str,
    pub event: &'a str,
    pub query: HashMap<String, String>,
}

impl PageColumns {
    /// The state for a page whose rows are `table` rows, with its built-in
    /// columns. Ids must be unique and DOM-safe, as `ListColumns` requires.
    pub fn mount(
        views: Arc<PageViews>,
        table: &str,
        builtins: Vec<BuiltinColumn>,
    ) -> std::result::Result<Self, SpecError> {
        if table.is_empty() || builtins.is_empty() || builtins.len() > 64 {
            return Err(SpecError(
                "a page needs a table and 1..=64 built-in columns",
            ));
        }
        let mut ids: Vec<&str> = Vec::new();
        for builtin in &builtins {
            if builtin.id.is_empty()
                || !builtin
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                || ids.contains(&builtin.id.as_str())
            {
                return Err(SpecError(
                    "built-in column ids must be unique DOM-safe strings",
                ));
            }
            ids.push(&builtin.id);
        }
        Ok(Self {
            views,
            page: table.into(),
            table: table.into(),
            view: View::new(table),
            defaults: builtins.iter().map(|b| b.id.clone()).collect(),
            mounted: builtins.len(),
            builtins,
            record_fields: Vec::new(),
            catalog: None,
            extras: Vec::new(),
            columns: Vec::new(),
            rows: Vec::new(),
            cost: None,
            since: String::new(),
            browser_zone: None,
            suggestions: Vec::new(),
            order: ColumnOrder::default(),
            scalar_sorts: BTreeMap::new(),
            saved: views::Saved::default(),
            named_views: false,
            explicit: false,
            database: None,
            offers: None,
            under: Vec::new(),
        })
    }

    /// Remember this list's columns and saved views under `page` instead of
    /// its catalog table name, so two pages over the same catalog table keep
    /// separate arrangements.
    pub fn for_page(mut self, page: &str) -> std::result::Result<Self, SpecError> {
        if !crate::shared_views::valid_page(page) {
            return Err(SpecError("page key must be a valid bounded identifier"));
        }
        self.page = page.into();
        Ok(self)
    }

    pub fn page(&self) -> &str {
        &self.page
    }

    pub fn table(&self) -> &str {
        &self.table
    }

    /// Page-owned defaults may include discovered paths. Catalog pruning still
    /// applies, and reset forgets the saved arrangement just as for built-ins.
    pub fn with_defaults(mut self, specs: &[&str]) -> Self {
        self.defaults = specs.iter().map(|spec| (*spec).to_owned()).collect();
        self
    }

    /// The database table the rows are records of: every column of it that is
    /// neither a built-in nor a field of the Grid table joins the picker, with
    /// the records it refers to (`base/table_columns`).
    pub fn with_database(mut self, table: &'static TableColumns) -> Self {
        self.database = Some(table);
        self
    }

    /// The rows belong to one record (a team's members): the first columns of
    /// the table's key hold these values, and the row's own key the last.
    pub fn under(mut self, parts: &[&dyn std::fmt::Display]) -> Self {
        self.under = parts.iter().map(ToString::to_string).collect();
        self
    }

    /// Read what the database table offers this reader now. [`Self::load`]
    /// does it for a page; a caller that only previews columns calls it first.
    pub async fn refresh_offers(
        &mut self,
        client: &tokio_postgres::Client,
        scope: &Scope,
    ) -> Result<()> {
        crate::page_metadata::authorize_table_page(client, scope, &self.table).await?;
        self.offers_from(client, scope, None).await
    }

    async fn offers_from(
        &mut self,
        client: &tokio_postgres::Client,
        scope: &Scope,
        catalog: Option<&Catalog>,
    ) -> Result<()> {
        let Some(table) = self.database else {
            return Ok(());
        };
        let mut drawn: Vec<String> = self.builtins.iter().map(|b| b.id.clone()).collect();
        let installed = crate::installed().map_err(|_| Error::Internal)?;
        let mut walked = Vec::new();
        if let Some(grid) = installed.table(&self.table) {
            let covered = crate::relations::covered(client, grid, table.table()).await?;
            drawn.extend(covered.fields);
            drawn.extend(covered.links.iter().cloned());
            walked = covered.links;
        }
        let relations = crate::relations::GridRelations { catalog };
        let offers = table
            .offers_by(Some(&relations), client, scope, &drawn)
            .await?;
        // The catalog walks these links itself, from the same column.
        self.offers = Some(offers.without_links(&walked));
        Ok(())
    }

    fn offered(&self) -> Vec<FlexColumn> {
        self.offers
            .as_ref()
            .map(Offers::columns)
            .unwrap_or_default()
    }

    /// Scalar facts already supplied by the owner's authorized read model.
    /// Keep the original defaults; add every other fact as an optional slot.
    /// Use contributed Grid record fields when the owner has a catalog table.
    pub fn with_record_slots(
        mut self,
        fields: &[bilibi_ui::RecordField],
    ) -> std::result::Result<Self, SpecError> {
        self.record_fields = fields.to_vec();
        let mut slots = BTreeMap::new();
        for builtin in &self.builtins {
            let path = fields
                .iter()
                .find(|field| field.slot_id().as_deref() == Some(builtin.id.as_str()))
                .map(|field| field.column.unwrap_or(field.id).to_owned())
                .unwrap_or_else(|| format!("builtin:{}", builtin.id));
            slots.insert(builtin.id.clone(), path);
        }
        for field in fields {
            let Some(column) = field.builtin() else {
                continue;
            };
            let path = field.column.unwrap_or(field.id);
            if column.id.is_empty()
                || !column
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
                || slots
                    .insert(column.id.clone(), path.to_owned())
                    .is_some_and(|previous| previous != path)
            {
                return Err(SpecError("record field slots must be unique DOM-safe ids"));
            }
            if let Some(builtin) = self.builtins.iter_mut().find(|b| b.id == column.id) {
                builtin.label = column.label;
                builtin.short_label = column.short_label;
                builtin.field = column.field;
            } else {
                self.builtins.push(column);
            }
        }
        Ok(self)
    }

    fn label_record_columns(&mut self) {
        let builtin_words: BTreeMap<_, _> = self
            .builtins
            .iter()
            .filter_map(|builtin| {
                self.builtin_word(builtin)
                    .map(|word| (builtin.id.clone(), word))
            })
            .collect();
        let root = self
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.table(&self.table).map(|root| (catalog, root)));
        for column in self.columns.iter_mut().chain(&mut self.suggestions) {
            let word = builtin_words.get(&column.spec).cloned().or_else(|| {
                self.record_fields
                    .iter()
                    .find(|field| {
                        field.column == Some(column.spec.as_str())
                            || field.slot == Some(column.spec.as_str())
                    })
                    .map(|field| {
                        root.map_or_else(
                            || field.label.to_owned(),
                            |(catalog, root)| crate::record_word(catalog, root, field),
                        )
                    })
            });
            if let Some(word) = word {
                column.label = word.clone();
                column.short_label = word;
            }
        }
    }

    fn builtin_word(&self, builtin: &BuiltinColumn) -> Option<String> {
        let (catalog, root) = self.root()?;
        self.builtin_field(builtin)
            .map(|field| crate::record_word(catalog, root, field))
            .or_else(|| {
                builtin
                    .field
                    .split_once('.')
                    .and_then(|(table, field)| catalog.field_name(table, field))
            })
            .or_else(|| catalog.field_name(root.id(), &builtin.id))
    }

    pub fn view(&self) -> &View {
        &self.view
    }

    /// Opt in only the scalar paths the owner can actually sort. Keys are
    /// catalog paths, values are the owner's validated list sort keys.
    pub fn with_scalar_sorts(mut self, sorts: BTreeMap<String, String>) -> Self {
        self.scalar_sorts = sorts;
        self
    }

    pub fn zoom(&self) -> u16 {
        self.view.zoom
    }

    pub fn mode(&self) -> RowMode {
        bilibi_ui::flex_table::row_mode(self.view.zoom)
    }

    /// Reads the walked columns, lenses, zoom and comparison date. The URL
    /// says them when it carries any of them; otherwise what the account last
    /// arranged on this page does, and the page's own columns when it
    /// arranged nothing.
    pub async fn from_params(
        &mut self,
        db: &Db,
        scope: &Scope,
        params: &HashMap<String, String>,
    ) -> Result<()> {
        self.named_views = true;
        self.explicit = View::carried(params);
        self.view = if self.explicit {
            View::from_params(params, &self.table)
        } else {
            self.views
                .fetch_for_page(db, scope, &self.page, &self.table)
                .await?
                .unwrap_or_else(|| View::new(&self.table))
        };
        self.suggestions.clear();
        self.refresh_views(db, scope).await?;
        Ok(())
    }

    pub fn event_values(payload: &Value) -> Result<HashMap<String, String>> {
        bilibi_ui::params::string_values_checked(payload, crate::shared_views::MAX_QUERY)
            .map_err(Error::refused)
    }

    /// The URL params a page merges into its own. Explicit arrangements keep
    /// a row-height marker so the address still wins over personal memory.
    pub fn params(&self) -> HashMap<String, String> {
        let mut params = self.view.to_params();
        if self.explicit {
            params.insert("z".into(), self.view.zoom.to_string());
        }
        params
    }

    /// Prepares the columns and rows for this page of keys (the owner's row
    /// identities as JSON scalars), under a fresh catalog for the scope, with
    /// the request's display context typing dates and timestamps.
    pub async fn load(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        keys: &[Value],
        display: &DisplayContext,
    ) -> Result<()> {
        let catalog = Catalog::for_scope(&**db.get().await?, scope).await?;
        self.load_in(db, scope, catalog, keys, display).await
    }

    /// [`Self::load`] with the catalog the owner built for this same scope
    /// while drawing this same page. Never keep one between draws: it holds
    /// what the reader may see at the moment it was built.
    pub async fn load_in(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        catalog: Catalog,
        keys: &[Value],
        display: &DisplayContext,
    ) -> Result<()> {
        if !catalog.is_for(scope) {
            return Err(Error::Internal);
        }
        let installed = crate::installed().map_err(|_| Error::Internal)?;
        if catalog.table(&self.table).is_none()
            && installed
                .table(&self.table)
                .is_some_and(crate::Table::has_additional_capabilities)
        {
            return Err(Error::Forbidden);
        }
        let catalog = catalog.without_custom_references();
        self.offers_from(db.get().await?, scope, Some(&catalog))
            .await?;
        if let Some(root) = catalog.table(&self.table) {
            self.record_fields = root.record_fields.clone();
        }
        let kept = self.split(&catalog);
        let builtins = &self.builtins;
        let default_ids = self.default_ids(&catalog);
        let extras: Vec<Column> = kept
            .iter()
            .filter_map(|kept| match kept {
                Kept::Walked(column) => Some((**column).clone()),
                Kept::Builtin(_) | Kept::Offered(_) => None,
            })
            .collect();
        let kept_specs: Vec<&str> = kept
            .iter()
            .map(|kept| match kept {
                Kept::Builtin(index) => builtins[*index].id.as_str(),
                Kept::Offered(column) => column.spec.as_str(),
                Kept::Walked(column) => column.spec.as_str(),
            })
            .collect();
        // The page's own order with nothing walked is the default, and the
        // URL says nothing about a default. A lens belongs to a walked column
        // that is shown; one named for anything else is dropped, not carried.
        self.view.columns =
            if kept_specs == default_ids.iter().map(String::as_str).collect::<Vec<_>>() {
                Vec::new()
            } else {
                kept_specs.iter().map(|spec| (*spec).to_owned()).collect()
            };
        let shown: Vec<&str> = extras.iter().map(|column| column.spec.as_str()).collect();
        self.view
            .lenses
            .retain(|spec, _| shown.contains(&spec.as_str()));

        let view = self.view.clone();
        let worn = |column: &Column| lens::normalize(view.lens(&column.spec), column);
        let with = |lenses: &[Lens]| -> Vec<String> {
            extras
                .iter()
                .filter(|column| lenses.contains(&worn(column)))
                .map(|column| column.spec.clone())
                .collect()
        };
        let clock = display.clock(self.browser_zone.as_deref(), jiff::Timestamp::now());
        // company-day: show the same comparison date the list projection uses.
        let since = view.since(clock.today);
        let visible = catalog.table(&self.table).is_some();
        let (projection, stats) = if extras.is_empty() || !visible || keys.is_empty() {
            (None, Stats::default())
        } else {
            let request = Lenses {
                trend: with(&[Lens::Trend]),
                delta: with(&[Lens::Delta]),
                clock,
                since: Some(since),
            };
            let specs: Vec<&str> = shown.clone();
            let projection =
                crate::project_lenses(db, scope, &self.table, keys, &specs, &request).await?;
            // Only a bar or a band is scaled to the column's range over the
            // whole table, so only then is that range read, and its cost with it.
            let scaled = with(&[Lens::Bar, Lens::Band]);
            let stats = if scaled.is_empty() {
                Stats::default()
            } else {
                crate::stats(db, scope, &self.table, &scaled).await?
            };
            (Some(projection), stats)
        };

        self.columns = kept
            .iter()
            .map(|kept| match kept {
                Kept::Builtin(index) => flex_column(&builtins[*index]),
                Kept::Offered(column) => (**column).clone().unsortable(),
                Kept::Walked(column) => lens::flex_column(column, worn(column)),
            })
            .collect();
        self.rows = keys
            .iter()
            .map(|key| {
                let text = key_text(key);
                let mut row = FlexRow::new(text.clone());
                if let Some(projection) = &projection {
                    if let Some(projected) = projection
                        .rows
                        .iter()
                        .find(|row| key_text(&row.key) == text)
                    {
                        for column in &projection.columns {
                            row = row.cell(
                                &column.id,
                                cell(projected, column, &stats, worn(column), display),
                            );
                        }
                    }
                }
                row
            })
            .collect();
        if let Some(offers) = &self.offers {
            let wanted: Vec<String> = self.columns.iter().map(|c| c.spec.clone()).collect();
            let stored = |key: &str| {
                let parts = self.under.iter().map(|part| part as &dyn std::fmt::Display);
                composite(
                    &parts
                        .chain([&key as &dyn std::fmt::Display])
                        .collect::<Vec<_>>(),
                )
            };
            let texts: Vec<String> = keys.iter().map(|key| stored(&key_text(key))).collect();
            let mut cells = offers.load(db, scope, &wanted, &texts, display).await?;
            for row in &mut self.rows {
                row.cells
                    .extend(cells.remove(&stored(&row.key)).unwrap_or_default());
            }
        }
        self.cost = lens::cost(stats.estimated_cost);
        self.since = since.to_string();
        self.extras = extras;
        self.catalog = Some(catalog);
        self.refresh_picker();
        self.label_record_columns();
        for column in &mut self.columns {
            column.added = !default_ids.contains(&column.spec);
            let path = self
                .record_fields
                .iter()
                .find(|field| field.slot_id().as_deref() == Some(column.spec.as_str()))
                .and_then(|field| field.column)
                .unwrap_or(&column.spec);
            if let Some(key) = self.scalar_sorts.get(path).filter(|_| {
                self.catalog.as_ref().is_some_and(|catalog| {
                    crate::scalar_expression(catalog, &self.table, path).is_ok()
                })
            }) {
                column.sortable = true;
                column.sort_key = Some(key.clone());
            }
        }
        Ok(())
    }

    /// The view's columns in order: a page's own built-in as itself, a walked
    /// column as the `Column` the catalog resolves it to. Built-ins keep the
    /// page's order when the view names none of them. A spec the catalog
    /// refuses is left out; nothing kept shows the page's own columns.
    fn split(&self, catalog: &Catalog) -> Vec<Kept> {
        let specs: Vec<&str> = if self.view.columns.is_empty() {
            self.defaults.iter().map(String::as_str).collect()
        } else {
            self.view.columns.iter().map(String::as_str).collect()
        };
        self.keep(catalog, specs)
    }

    /// The page's default columns that the catalog lets this scope see, in
    /// the page's order: what a view with no columns of its own shows.
    fn default_ids(&self, catalog: &Catalog) -> Vec<String> {
        let specs = self.defaults.iter().map(String::as_str).collect();
        self.keep(catalog, specs)
            .iter()
            .map(|kept| match kept {
                Kept::Builtin(index) => self.builtins[*index].id.clone(),
                Kept::Offered(column) => column.spec.clone(),
                Kept::Walked(column) => column.spec.clone(),
            })
            .collect()
    }

    fn keep(&self, catalog: &Catalog, specs: Vec<&str>) -> Vec<Kept> {
        let root = catalog.table(&self.table);
        let offered = self.offered();
        let mut kept = Vec::new();
        let mut walked = 0;
        for spec in specs {
            if let Some(index) = self.builtins.iter().position(|b| b.id == spec) {
                if self.builtin_allowed(catalog, &self.builtins[index]) {
                    kept.push(Kept::Builtin(index));
                }
            } else if let Some(column) = offered.iter().find(|column| column.spec == spec) {
                kept.push(Kept::Offered(Box::new(column.clone())));
            } else if let Some(column) = root
                .filter(|_| walked < MAX_COLUMNS)
                .and_then(|root| catalog.resolve(root, spec).ok())
            {
                walked += 1;
                kept.push(Kept::Walked(Box::new(column)));
            }
        }
        if kept.is_empty() {
            kept = self
                .builtins
                .iter()
                .enumerate()
                .take(self.mounted)
                .filter(|(_, builtin)| self.builtin_allowed(catalog, builtin))
                .map(|(index, _)| Kept::Builtin(index))
                .collect();
        }
        kept
    }

    fn builtin_field(&self, builtin: &BuiltinColumn) -> Option<&bilibi_ui::RecordField> {
        self.record_fields
            .iter()
            .find(|field| field.slot_id().as_deref() == Some(builtin.id.as_str()))
    }

    fn builtin_allowed(&self, catalog: &Catalog, builtin: &BuiltinColumn) -> bool {
        let Some(field) = self.builtin_field(builtin) else {
            return true;
        };
        catalog.table(&self.table).is_none_or(|root| {
            field
                .column
                .is_some_and(|path| catalog.resolve(root, path).is_ok())
        })
    }

    /// Page-owned columns this reader may add, using the same pruning as the page.
    pub fn available_builtins(&mut self, catalog: &Catalog) -> Vec<(String, String)> {
        self.catalog = Some(catalog.clone());
        if let Some(root) = catalog.table(&self.table) {
            self.record_fields = root.record_fields.clone();
        }
        self.builtins
            .iter()
            .filter(|builtin| self.builtin_allowed(catalog, builtin))
            .map(|builtin| {
                (
                    builtin.id.clone(),
                    self.builtin_word(builtin)
                        .unwrap_or_else(|| builtin.label.clone()),
                )
            })
            .chain(
                self.offered()
                    .into_iter()
                    .map(|column| (column.spec, column.label)),
            )
            .collect()
    }

    /// Resolve the same columns a page would show for this reader, without loading rows.
    pub fn preview_columns(&mut self, catalog: &Catalog, view: View) -> Vec<(String, String)> {
        self.view = view;
        self.catalog = Some(catalog.clone());
        if let Some(root) = catalog.table(&self.table) {
            self.record_fields = root.record_fields.clone();
        }
        self.split(catalog)
            .iter()
            .map(|kept| match kept {
                Kept::Builtin(index) => {
                    let builtin = &self.builtins[*index];
                    (
                        builtin.id.clone(),
                        self.builtin_word(builtin)
                            .unwrap_or_else(|| builtin.label.clone()),
                    )
                }
                Kept::Offered(column) => (column.spec.clone(), column.label.clone()),
                Kept::Walked(column) => (column.spec.clone(), column.label.clone()),
            })
            .collect()
    }

    /// The flexible table over the page's rows (this state's [`Self::rows`]
    /// with the page's slots filled in), wearing the arranged zoom, lenses,
    /// comparison date and the available columns. The page still sets its
    /// caption, frame, sort and empty state.
    pub fn flex_table<'a>(&'a self, id: &'a str, rows: Vec<FlexRow>) -> FlexTable<'a> {
        let mut table = FlexTable::new(id, self.columns.clone(), rows);
        table.zoom = self.view.zoom;
        table.cost = self.cost;
        table.since = Some(&self.since);
        table.suggestions = self.suggestions.clone();
        table.order = self.tab_order();
        if self.named_views {
            table.views = Some(self.views_bar());
        }
        table
    }

    /// The table tab's columns in order, hidden ones included.
    fn tab_order(&self) -> Vec<String> {
        let specs = |columns: &[FlexColumn]| -> Vec<String> {
            let own = columns.iter().filter(|column| !column.linked());
            own.map(|column| column.spec.clone()).collect()
        };
        let shown = if self.view.columns.is_empty() {
            self.columns.iter().map(|c| c.spec.clone()).collect()
        } else {
            self.view.columns.clone()
        };
        let mut own = specs(&self.columns);
        own.extend(specs(&self.suggestions));
        self.order.specs(&self.defaults, &own, &shown)
    }

    /// Applies one `flex_table` op (the event's values as strings). A
    /// changed arrangement has already been remembered for the account.
    pub async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        params: &HashMap<String, String>,
        caller: ViewCaller<'_>,
    ) -> Result<Outcome> {
        crate::page_metadata::authorize_table_page(
            &bilibi_tenancy::UnitRead(db),
            scope,
            &self.table,
        )
        .await?;
        let get = |key: &str| params.get(key).map(String::as_str).unwrap_or("");
        if get("op") == "browser_timezone" {
            self.browser_zone = params
                .get("timezone")
                .filter(|zone| bilibi_datetime::valid_timezone(zone))
                .cloned();
            return Ok(Outcome::Patch);
        }
        let spec = get("spec");
        if get("op") == "sort" {
            let catalog = {
                let client = db.get().await?;
                Catalog::for_scope(&**client, scope)
                    .await?
                    .without_custom_references()
            };
            let requested = get("sort");
            let path = self
                .record_fields
                .iter()
                .find(|field| field.slot_id().as_deref() == Some(requested))
                .and_then(|field| field.column)
                .unwrap_or(requested);
            if let Some((path, key)) = self
                .scalar_sorts
                .iter()
                .find(|(candidate, key)| candidate.as_str() == path || key.as_str() == requested)
            {
                return Ok(
                    if crate::scalar_expression(&catalog, &self.table, path).is_ok() {
                        Outcome::Sort(key.clone())
                    } else {
                        Outcome::Noop
                    },
                );
            }
            self.catalog = Some(catalog);
            return Ok(self
                .builtins
                .iter()
                .find(|b| {
                    b.id == get("sort")
                        && self
                            .catalog
                            .as_ref()
                            .is_none_or(|catalog| self.builtin_allowed(catalog, b))
                })
                .and_then(|b| b.sort.clone())
                .map_or(Outcome::Noop, Outcome::Sort));
        }
        if let Some(outcome) = self.handle_views(db, scope, params, caller).await? {
            return Ok(outcome);
        }
        // An empty column list means the page default; an op that changes
        // columns starts from that default spelled out, so a built-in is
        // never lost.
        let builtin_ids = self.catalog.as_ref().map_or_else(
            || self.defaults.clone(),
            |catalog| self.default_ids(catalog),
        );
        if self.view.columns.is_empty() {
            self.view.columns.clone_from(&builtin_ids);
        }
        let order = self.tab_order();
        let outcome = match get("op") {
            op @ ("add" | "remove" | "move") => {
                let shown = &mut self.view.columns;
                let changed = self.order.apply(order, shown, op, spec, get("before"));
                if changed && op == "remove" {
                    self.view.lenses.remove(spec);
                }
                changed
            }
            // A lens belongs to a walked column the table shows, normalized
            // to what that column allows.
            "lens" if !spec.is_empty() && !get("lens").is_empty() => {
                match self.extras.iter().find(|column| column.spec == spec) {
                    Some(column) => {
                        let lens = lens::normalize(get("lens"), column);
                        self.view.put_lens(spec, lens.as_str());
                        true
                    }
                    None => false,
                }
            }
            "zoom" if matches!(get("dir"), "in" | "out") => {
                self.view
                    .put_zoom(step_zoom(self.view.zoom, get("dir") == "in"));
                true
            }
            // A preset names the height it sets, so pressing one twice, or
            // pressing it while the last press is still on its way back,
            // lands on the same rows.
            "zoom_preset" => match RowMode::parse(get("preset")) {
                Some(mode) => {
                    self.view.put_zoom(mode.zoom());
                    true
                }
                None => false,
            },
            "reset" => {
                self.view.reset();
                self.order.clear();
                true
            }
            "since" => {
                self.view.put_since(params.get("since").map(String::as_str));
                true
            }
            // Rollup expansion needs a Grid read this port does not have yet.
            _ => false,
        };
        self.unspell(&builtin_ids);
        if !outcome {
            return Ok(Outcome::Noop);
        }
        self.suggestions.clear();
        // Kept or not, the page goes on to show what was arranged; a write
        // the store refused costs the memory of it, not the arrangement.
        let _ = self
            .views
            .remember_for_page(db, scope, &self.page, &self.view)
            .await;
        Ok(Outcome::Patch)
    }

    /// The page's own order with nothing walked is the default, which
    /// neither the URL nor the account's memory spells out.
    fn unspell(&mut self, builtin_ids: &[String]) {
        if self.view.columns == builtin_ids {
            self.view.columns.clear();
        }
    }
}

/// The owner's key as the FlexTable names the row: a string as itself, a
/// number as its digits.
pub fn key_text(key: &Value) -> String {
    match key {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn cell(
    row: &crate::Row,
    column: &Column,
    stats: &Stats,
    lens: Lens,
    display: &DisplayContext,
) -> bilibi_ui::flex_table::Cell {
    let extras = lens::Extras {
        series: row.series.get(&column.id).map(Vec::as_slice),
        before: row.before.get(&column.id),
    };
    lens::cell(
        row.cells.get(&column.id).unwrap_or(&Value::Null),
        column,
        stats.ranges.get(&column.id),
        lens,
        extras,
        display,
    )
}
