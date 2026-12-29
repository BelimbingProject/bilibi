//! The index and create dialog for tenant and mounted pick-lists.
use super::{
    clear_flash, dom, flash_map, outcome, render, Draft, KeyCell, Pages, Standing, Values, View,
    DESCRIPTION, INDEX, PAGE_SIZES,
};
use crate::{ListInfo, Reach};
use askama::Template;
use bilibi_agent_api::Error as ContractError;
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    lists::RecordLink,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    params, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome, Combobox,
    CreateButton, Field, FilterToolbar, FlexRow, FlexTable, Form, Header, Html, ListColumns,
    ListSpec, ListState, Modal, Pagination, RowMode, StatusKind, TableEmpty, ToolbarControl,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/picklists",
    static LISTS = bilibi_table_columns::TableColumns::new("base_picklist_lists")
        .key(&["key"])
        .shown(&[("label", "list")]);
}

static LISTS_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("pick-list list spec")
});
// ---------------------------------------------------------------- the lists

/// One mounted list as the index shows it.
struct Summary {
    list: ListInfo,
    parent: Option<String>,
    active: i64,
    retired: i64,
}

fn index_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("list", "List"),
        BuiltinColumn::new("key", "Key"),
        BuiltinColumn::new("reach", "Kept by"),
        BuiltinColumn::new("parent", "Depends on"),
        BuiltinColumn::new("values", "Values"),
    ]
}

pub(super) struct Index {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    framed: bool,
    rows: usize,
    flash: Option<(StatusKind, String)>,
    draft: Option<Draft>,
}
impl Index {
    pub(super) fn new(pages: Pages, query: &HashMap<String, String>, framed: bool) -> Result<Self> {
        let views = pages.views.clone();
        // columns: LISTS
        let columns = KeptColumns::later(
            views.clone(),
            "base-picklists",
            ListColumns::mount("picklists", index_columns()).map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            state: ListState::parse(query, LISTS_SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            rows_changed: true,
            framed,
            rows: 0,
            flash: None,
            draft: None,
        })
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<String>> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self
                .columns
                .handle(
                    db,
                    scope,
                    &params::string_values_checked(value, params::FIELD_LIMIT)
                        .map_err(Error::refused)?,
                )
                .await
            {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => clear_flash(&mut self.flash, get("key")),
            "new_list" => self.draft = Some(Draft::default()),
            "close_list" => self.draft = None,
            "create_list" => {
                let posted = params::form_values_checked(value, "list", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let mut input = json!({
                    "label": posted.get("label").map(String::as_str).unwrap_or_default(),
                });
                if let Some(key) = posted.get("key").filter(|key| !key.trim().is_empty()) {
                    input["list"] = json!(key);
                }
                if let Some(parent) = posted.get("parent").filter(|parent| !parent.is_empty()) {
                    input["parent"] = json!(parent);
                }
                let call = Values::call(
                    scope,
                    credential,
                    "create_list",
                    "base.picklists.list.create",
                );
                match self.pages.contracts.submit(db, &call, input).await {
                    Ok(result) => {
                        let key = result["result"]["key"].as_str().ok_or(Error::Internal)?;
                        return Ok(Some(format!("{INDEX}/{key}")));
                    }
                    Err(ContractError::InvalidInput(errors)) => {
                        let errors = errors
                            .into_iter()
                            .map(|(field, reasons)| {
                                (if field == "list" { "key".into() } else { field }, reasons)
                            })
                            .collect();
                        self.draft = Some(Draft {
                            values: posted,
                            errors,
                        });
                    }
                    other => {
                        self.draft = Some(Draft {
                            values: posted,
                            errors: BTreeMap::new(),
                        });
                        if let Err(message) = outcome(other)? {
                            self.flash = Some((StatusKind::Error, message));
                        }
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let standing = Standing::load(&**client, scope).await?;
        let mut all = Vec::new();
        let lists = pages.lists.available(&**client, scope).await?;
        let shown: Vec<_> = lists
            .iter()
            .filter(|list| standing.sees(list))
            .cloned()
            .collect();
        let counts = pages.lists.value_counts(&**client, scope, &shown).await?;
        for list in &shown {
            if !bilibi_ui::matches_search(&self.state.search, &[&list.label, &list.key]) {
                continue;
            }
            let (active, retired) = counts.get(&list.key).copied().unwrap_or_default();
            all.push(Summary {
                list: list.clone(),
                parent: list
                    .parent
                    .as_deref()
                    .and_then(|key| {
                        lists
                            .iter()
                            .find(|parent| parent.key == key && standing.sees(parent))
                    })
                    .map(|parent| parent.label.clone()),
                active,
                retired,
            });
        }
        let page = self.state.paginate(&all);
        let (entries, counts) = (page.entries, page.counts);
        self.rows = entries.len();
        if self.rows_changed {
            self.columns
                .load(entries, |summary| summary.list.key.to_owned());
        }
        let header = render(Header {
            title: Html::text("Pick-lists"),
            actions: if standing.capabilities.contains(crate::MANAGE) {
                render(CreateButton {
                    noun: "Pick-list",
                    id: "picklists-new",
                    event: "new_list",
                    button_type: "button",
                    ..CreateButton::default()
                })?
            } else {
                Html::EMPTY
            },
            subtitle: DESCRIPTION,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "picklists-filters",
            vec![ToolbarControl::search(
                "picklists-search",
                "search",
                "Search lists",
                &form["search"],
                "Search by label...",
            )],
        ))?;
        let compact = self.columns.mode() == RowMode::Compact;
        let mut rows = Vec::with_capacity(entries.len());
        for summary in entries {
            let list = &summary.list;
            let href = INDEX.to_owned() + "/" + &list.key;
            let mut row = FlexRow::new(list.key.clone())
                .slot(
                    "list",
                    render(RecordLink {
                        workspace: self.framed,
                        kind: "base/picklists",
                        record_id: &list.key,
                        href: &href,
                        class: "",
                        body: Html::text(&list.label),
                    })?,
                )
                .slot("key", render(KeyCell { text: &list.key })?)
                .slot(
                    "reach",
                    Html::text(match list.reach {
                        Reach::Tenant if list.declaration.is_none() => "This organisation",
                        Reach::Tenant => "Each organisation",
                        Reach::Installation => "The platform operator",
                    }),
                )
                .slot(
                    "parent",
                    Html::text(summary.parent.as_deref().unwrap_or("—")),
                )
                .slot(
                    "values",
                    Html::text(&if compact || summary.retired == 0 {
                        summary.active.to_string()
                    } else {
                        format!("{} ({} retired)", summary.active, summary.retired)
                    }),
                );
            row.dom_id = Some(format!("picklist-{}", dom(&list.key)));
            rows.push(row);
        }
        let keys = entries.iter().map(|summary| summary.list.key.clone());
        LISTS.load(db, scope, &mut self.columns, keys).await?;
        let mut table = FlexTable::new("picklists", self.columns.flex_columns(), rows)
            .pagination(Pagination::new("picklists-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.caption = "Pick-lists";
        table.framed = false;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.state.search.trim().is_empty() {
                    "No pick-lists yet."
                } else {
                    "No pick-list matches this search."
                },
            )));
        }
        let card = render(Card {
            id: "picklists-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        View {
            id: "picklists-index",
            flash: flash_map(&self.flash),
            header,
            toolbar,
            card,
            dialog: match &self.draft {
                Some(draft) if standing.capabilities.contains(crate::MANAGE) => {
                    self.list_dialog(draft, &lists)?
                }
                _ => Html::EMPTY,
            },
        }
        .render()
        .map_err(|_| Error::Internal)
    }
    fn list_dialog(&self, draft: &Draft, lists: &[ListInfo]) -> Result<Html> {
        let value = |key: &str| draft.values.get(key).cloned().unwrap_or_default();
        let errors = |key: &str| draft.errors.get(key).cloned().unwrap_or_default();
        let mut body = render(
            Field::in_form("list", "label")
                .id("picklists-name")
                .label("Name")
                .value(value("label"))
                .attr("maxlength", "120")
                .errors(errors("label"))
                .required(),
        )?;
        body.push(&render(
            Field::in_form("list", "key")
                .id("picklists-key")
                .label("Key")
                .value(value("key"))
                .attr("maxlength", "64")
                .hint("Blank generates the key from the name, and it never changes.")
                .errors(errors("key")),
        )?);
        body.push(&render(
            Combobox::new("picklists-parent", "list[parent]")
                .label("Depends on")
                .placeholder("No other list")
                .errors(errors("parent"))
                .value(value("parent"))
                .options(
                    lists
                        .iter()
                        .filter(|list| list.usable_in_custom_fields())
                        .map(|list| Choice::new(&list.label, &list.key).detail(&list.key))
                        .collect(),
                )
                .hint("Optional parent list for values under another list, such as reasons under stages (cannot change later)."),
        )?);
        let mut actions = render(Button {
            event: "close_list",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            variant: ButtonVariant::Primary,
            button_type: "submit",
            working: "Creating…",
            body: Html::text("Create pick-list"),
            ..Button::default()
        })?);
        render(Modal {
            id: "picklists-new-dialog",
            title: "New pick-list",
            cancel_event: "close_list",
            flash: Some(flash_map(&self.flash)),
            body: render(Form {
                id: "picklists-new-form",
                event: "create_list",
                body,
                actions,
                ..Form::default()
            })?,
            ..Modal::default()
        })
    }
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state = ListState::parse(values, LISTS_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
                    self.columns.at_address(values);
                }
                LiveInput::Event(value) => {
                    if let Some(url) = self
                        .event(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(LiveBody {
                            redirect: Some(url),
                            flash: Some((StatusKind::Success, "Pick-list created.".into())),
                            ..LiveBody::default()
                        });
                    }
                }
            }
            let html = self.render(request.db, request.scope).await?;
            let mut query = self.state.to_params();
            query.extend(self.columns.params());
            Ok(LiveBody {
                html,
                query,
                rows: self.rows,
                ..LiveBody::default()
            })
        })
    }
}
