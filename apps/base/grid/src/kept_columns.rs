//! A list that draws its own columns ([`ListColumns`]) and keeps what each
//! account arranged, as [`crate::PageColumns`] does for a list with catalog
//! columns. A column a person removes stays removed after a reload and a later
//! visit, until they add it back or press Reset.
//!
//! The list holds one [`KeptColumns`] in its live state, uses it as it would a
//! [`ListColumns`] (it dereferences to one) and:
//!
//! 1. opens it with [`KeptColumns::open`], or, where the constructor cannot
//!    read the database, holds [`KeptColumns::later`] and calls
//!    [`KeptColumns::ready`] each time it draws;
//! 2. passes its `grid` event to [`KeptColumns::handle`].
//!
//! The table the address describes (a page's own list) also calls
//! [`KeptColumns::reopen`] on each new address and answers `LiveBody.query` as
//! [`KeptColumns::query`] of its own query. An address that carries `cols` or
//! `z` wins over what was kept and changes nothing kept until the person
//! arranges something. Any other table on the page (a panel, a section, a
//! record's lines) opens with an empty query and stays out of the address.
use crate::{view::View, PageViews};
use bilibi_database::{Db, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{list_columns::DEFAULT_ZOOM, ColumnsOutcome, ListColumns, ListState};
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    sync::Arc,
};

#[derive(Clone)]
pub struct KeptColumns {
    columns: ListColumns,
    views: Arc<PageViews>,
    page: String,
    /// What this list's parameters start with in the address.
    prefix: &'static str,
    /// The address named the arrangement, so it goes on naming it.
    carried: bool,
    /// The address of a list not yet [`ready`](Self::ready).
    pending: Option<HashMap<String, String>>,
}

impl KeptColumns {
    /// `columns` as the address (`query`) says, else as this account left
    /// `page`. `page` is the list's name in the account's memory: the same for
    /// every record a table is shown on, and at most 90 bytes.
    pub async fn open(
        views: Arc<PageViews>,
        db: &Db,
        scope: &Scope,
        page: &str,
        columns: ListColumns,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let mut kept = Self::later(views, page, columns, query);
        kept.ready(db, scope).await?;
        Ok(kept)
    }

    /// [`Self::open`] in two steps, for a page that is built before it can read
    /// the database: the arrangement is taken at the first [`Self::ready`].
    pub fn later(
        views: Arc<PageViews>,
        page: &str,
        columns: ListColumns,
        query: &HashMap<String, String>,
    ) -> Self {
        Self {
            columns,
            views,
            page: page.into(),
            prefix: "",
            carried: false,
            pending: Some(query.clone()),
        }
    }

    /// Names the list's parameters `{prefix}cols` and `{prefix}z`, for the
    /// second list of an address.
    pub fn prefixed(mut self, prefix: &'static str) -> Self {
        self.prefix = prefix;
        self
    }

    /// Takes the arrangement a [`Self::later`] list is still waiting for. Does
    /// nothing after the first time, so a page calls it wherever it draws.
    pub async fn ready(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        if let Some(query) = &self.pending {
            let query = query.clone();
            self.reopen(db, scope, &query).await?;
        }
        Ok(())
    }

    /// [`Self::reopen`] for a caller that cannot read the database where the
    /// address arrives: the next [`Self::ready`] takes it.
    pub fn at_address(&mut self, query: &HashMap<String, String>) {
        self.pending = Some(query.clone());
    }

    /// Takes the arrangement of a new address, or the kept one when the address
    /// names none.
    pub async fn reopen(
        &mut self,
        db: &Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        self.carried = ["cols", "z"]
            .iter()
            .any(|name| query.contains_key(&format!("{}{name}", self.prefix)));
        if self.carried {
            self.columns.from_prefixed_params(self.prefix, query);
        } else {
            let kept = self.views.fetch(db, scope, &self.page).await?;
            self.columns
                .from_params(&kept.map(|view| view.to_params()).unwrap_or_default());
        }
        self.pending = None;
        Ok(())
    }

    /// [`ListColumns::handle`], keeping what it arranged for the account. A
    /// write the store refused costs the memory, not the arrangement on screen.
    pub async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        values: &HashMap<String, String>,
    ) -> ColumnsOutcome {
        // A list not yet drawn takes what was kept first, so the change lands
        // on it. When that cannot be read, nothing kept is written over.
        if self.ready(db, scope).await.is_err() {
            return self.columns.handle(values);
        }
        let outcome = self.columns.handle(values);
        if outcome == ColumnsOutcome::Update {
            self.carried = false;
            let view = View::from_params(&self.columns.to_params(), &self.page);
            let _ = self.views.remember(db, scope, &view).await;
        }
        outcome
    }

    /// [`ListColumns::handle_sort`] through [`Self::handle`], so a list that
    /// keeps its sort in a [`ListState`] keeps its columns too.
    pub async fn handle_sort(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        values: &HashMap<String, String>,
        list: &mut ListState,
    ) -> Option<ColumnsOutcome> {
        match self.handle(db, scope, values).await {
            ColumnsOutcome::Sort(key) if !list.next_sort(&key) => None,
            outcome => Some(outcome),
        }
    }

    /// `query` (the list's own, for `LiveBody.query`) with [`Self::params`].
    pub fn query(&self, mut query: HashMap<String, String>) -> HashMap<String, String> {
        query.extend(self.params());
        query
    }

    /// The `cols` and `z` the address should carry.
    pub fn params(&self) -> HashMap<String, String> {
        let mut params = self.columns.to_prefixed_params(self.prefix);
        // An address that named the default columns keeps naming something, so
        // a reload shows them and not the kept arrangement.
        if self.carried && params.is_empty() {
            params.insert(format!("{}z", self.prefix), DEFAULT_ZOOM.to_string());
        }
        params
    }
}

impl Deref for KeptColumns {
    type Target = ListColumns;

    fn deref(&self) -> &ListColumns {
        &self.columns
    }
}

impl DerefMut for KeptColumns {
    fn deref_mut(&mut self) -> &mut ListColumns {
        &mut self.columns
    }
}
