//! `/geonames/countries`: the searchable, sortable
//! Countries index with its built-in columns, an inline local-name
//! correction per row and the operator's Update, which refreshes the
//! countries dataset from GeoNames in the background and reports what it did.
use super::{update::Update, *};
use crate::{refresh, CountryIndex};
use bilibi_grid::KeptColumns;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, Subscription},
    params, Card, ColumnsOutcome, CommitStates, CommitStatus, FilterToolbar, FlexRow, FlexTable,
    Header, InlineEdit, InlineField, ListColumns, PageCounts, Pagination, TableEmpty,
    ToolbarControl,
};
use std::sync::LazyLock;

bilibi_table_columns::table_columns! { "core/geonames",
    static COUNTRIES = bilibi_table_columns::TableColumns::new("geonames_countries")
        .viewed_by(&[crate::contributions::VIEW, crate::contributions::LIST])
        .unscoped("Place names are one list for the whole installation; every tenant reads them");
}

const DENIED: &str = "update countries";
const NOT_SAVED: &str = "Failed to save country name.";

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    spec(
        &[
            ("iso", SortDir::Asc),
            ("country", SortDir::Asc),
            ("capital", SortDir::Asc),
            ("phone", SortDir::Asc),
            ("currency_code", SortDir::Asc),
            ("population", SortDir::Desc),
            ("updated_at", SortDir::Desc),
        ],
        "country",
        &[],
    )
});
fn builtins() -> Vec<BuiltinColumn> {
    vec![
        sortable("iso", "ISO", "countries-sort-iso").grid_field("countries.iso"),
        sortable("country", "Country", "countries-sort-country").grid_field("countries.country"),
        sortable("capital", "Capital", "countries-sort-capital").grid_field("countries.capital"),
        sortable("phone", "Phone", "countries-sort-phone").grid_field("countries.phone"),
        sortable("currency_code", "Currency", "countries-sort-currency")
            .grid_field("countries.currency_code"),
        sortable("population", "Population", "countries-sort-population")
            .grid_field("countries.population")
            .right(),
        sortable("updated_at", "Updated", "countries-sort-updated"),
    ]
}

#[derive(Template)]
#[template(path = "geonames_countries.html")]
struct View<'a> {
    flash: FlashMap<'a>,
    header: Html,
    toolbar: Html,
    card: Html,
}

struct Shown {
    page: crate::Page<CountryIndex>,
    reader: Reader,
}

pub(super) struct Countries {
    pages: Pages,
    list: ListState,
    columns: KeptColumns,
    flash: Flash,
    statuses: CommitStates,
    shown: Option<Shown>,
    update: Update,
}

impl Countries {
    pub fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        // columns: COUNTRIES
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-geonames-countries",
            ListColumns::mount("countries-table", builtins()).map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            list: parse(query, &SPEC)?,
            columns,
            flash: Flash::default(),
            statuses: CommitStates::default(),
            shown: None,
            update: Update::new(update::Spec {
                contract: refresh::COUNTRIES,
                noun: "Countries",
                button_id: "countries-update",
                event: "update-countries",
                denied: DENIED,
            }),
        })
    }

    async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        let reader = reader(db, &self.pages, scope).await?;
        let mut page = self
            .pages
            .geonames
            .page_countries(db, &index_query(&self.list))
            .await?;
        if self.list.clamp_to_last_page(page.total_pages, true) {
            page = self
                .pages
                .geonames
                .page_countries(db, &index_query(&self.list))
                .await?;
        }
        self.shown = Some(Shown { page, reader });
        Ok(())
    }

    async fn save_name(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        id: Option<&str>,
        expected_name: &str,
        value: &str,
    ) -> Result<()> {
        let Some(id) = params::positive_id(id) else {
            self.flash.put(StatusKind::Error, NOT_SAVED);
            return Ok(());
        };
        let field = format!("country-{id}-name");
        match self
            .pages
            .submit::<CountryIndex>(
                db,
                scope,
                credential,
                "save-country-name",
                crate::operations::COUNTRY,
                serde_json::json!({"id": id, "expected_name": expected_name, "name": value}),
            )
            .await
        {
            Ok(updated) => {
                if let Some(shown) = &mut self.shown {
                    for entry in &mut shown.page.entries {
                        if entry.id == updated.id {
                            *entry = updated.clone();
                        }
                    }
                }
                self.statuses.put(field, CommitStatus::Saved);
                self.flash.clear();
            }
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.statuses.clear_saved();
                if let Some(shown) = &mut self.shown {
                    shown.reader.can_update = false;
                }
                self.flash
                    .put(StatusKind::Error, bilibi_ui::forbidden(DENIED));
            }
            Err(ContractError::InvalidInput(errors)) => {
                let reasons: Vec<&str> = errors.values().flatten().map(String::as_str).collect();
                self.statuses.put(
                    field,
                    CommitStatus::refusal("Country name", value, &reasons),
                );
                self.flash.put(StatusKind::Error, NOT_SAVED);
            }
            Err(_) => {
                self.statuses.put(field, CommitStatus::failure());
                self.flash.put(StatusKind::Error, NOT_SAVED);
            }
        }
        Ok(())
    }

    pub async fn view(&mut self, db: &mut Db, scope: &Scope, requery: bool) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "countries").await?;
        if requery || self.shown.is_none() {
            self.load(db, scope).await?;
        }
        let shown = self.shown.as_ref().ok_or(Error::Internal)?;
        let can_update = shown.reader.can_update;

        let actions = if can_update {
            self.update.button()?
        } else {
            Html::EMPTY
        };
        let header = render(Header {
            title: Html::text("Countries"),
            actions,
            ..Header::default()
        })?;
        let form = self.list.filters_form();
        let toolbar = render(FilterToolbar::new(
            "countries-filters",
            vec![ToolbarControl::search(
                "countries-search",
                "search",
                "Search countries",
                &form["search"],
                "Search by country name or ISO code...",
            )],
        ))?;

        let mut rows = Vec::with_capacity(shown.page.entries.len());
        for country in &shown.page.entries {
            let id = country.id;
            let mut row = FlexRow::new(id.to_string());
            row.dom_id = Some(format!("country-{id}"));
            let name = if can_update {
                let field_id = format!("country-{id}-name");
                let mut field = InlineField::new(
                    &field_id,
                    "country",
                    words.field("country", "Country name"),
                    &country.country,
                )
                .status(self.statuses.get(&field_id));
                field.id_value = id.to_string();
                field.save_event = "save-country-name".into();
                render(InlineEdit { field })?
            } else {
                Html::raw(format!(
                    "<span class=\"font-medium text-ink\">{}</span>",
                    Html::text(&country.country)
                ))
            };
            row = row
                .slot(
                    "iso",
                    Html::raw(format!(
                        "<span class=\"whitespace-nowrap font-medium tabular-nums text-ink\">{}</span>",
                        Html::text(&country.iso)
                    )),
                )
                .slot("country", name)
                .slot("capital", muted(country.capital.as_deref(), true))
                .slot(
                    "phone",
                    muted(country.phone.as_deref().map(format_phone).as_deref(), true),
                )
                .slot("currency_code", muted(country.currency_code.as_deref(), false))
                .slot(
                    "population",
                    muted(Some(&format_integer(country.population)), true),
                )
                .slot(
                    "updated_at",
                    date_cell(
                        &shown.reader.display,
                        &format!("country-{id}-updated"),
                        country.updated_at,
                    )?,
                );
            rows.push(row);
        }
        let counts = PageCounts::new(
            self.list.page,
            self.list.page_size,
            shown.page.total_entries,
        );
        COUNTRIES
            .load(
                db,
                scope,
                &mut self.columns,
                shown.page.entries.iter().map(|country| country.id),
            )
            .await?;
        let mut table = FlexTable::new("countries-table", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(Pagination::new("countries-pagination", counts, &PAGE_SIZES));
        self.columns.apply_to(&mut table);
        table.framed = false;
        table.caption = "Countries";
        if shown.page.entries.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text("No countries found.")));
        }
        let card = render(Card {
            id: "countries-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        View {
            flash: self.flash.map(),
            header,
            toolbar,
            card,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for Countries {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut requery = self.update.settle(&mut self.flash);
            match request.input {
                LiveInput::Refresh => requery = true,
                LiveInput::Params(values) => {
                    self.columns.at_address(values);
                    self.list = parse(values, &SPEC)?;
                    requery = true;
                }
                LiveInput::Event(event) => {
                    let get = |key: &str| event.get(key).and_then(Value::as_str);
                    match get("type") {
                        Some("filters") => {
                            apply_filters(
                                &mut self.list,
                                &params::form_values_checked(
                                    event,
                                    FILTERS_FORM,
                                    params::FIELD_LIMIT,
                                )
                                .map_err(bilibi_database::Error::refused)?,
                            );
                            requery = true;
                        }
                        Some("sort") => {
                            if !self.list.next_sort(get("sort").unwrap_or_default()) {
                                return Err(Error::Invalid);
                            }
                            requery = true;
                        }
                        Some("grid") => match self
                            .columns
                            .handle(request.db, request.scope, &grid_values(event))
                            .await
                        {
                            ColumnsOutcome::Sort(key) => {
                                if !self.list.next_sort(&key) {
                                    return Err(Error::Invalid);
                                }
                                requery = true;
                            }
                            ColumnsOutcome::Update | ColumnsOutcome::Noop => {}
                        },
                        Some("page") => {
                            self.list.put_page(get("page"));
                            requery = true;
                        }
                        Some("update-countries") => {
                            self.update
                                .start(&mut request, &self.pages, &mut self.flash)
                                .await?
                        }
                        Some("save-country-name") => {
                            let value = get("value").ok_or(Error::Invalid)?;
                            if get("field") != Some("country") || value.len() > 4096 {
                                return Err(Error::Invalid);
                            }
                            let expected_name = get("original").ok_or(Error::Invalid)?;
                            self.save_name(
                                request.db,
                                request.scope,
                                request.credential,
                                get("id"),
                                expected_name,
                                value,
                            )
                            .await?;
                        }
                        Some("clear-flash") => self.flash.dismiss(get("key")),
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self.view(request.db, request.scope, requery).await?;
            Ok(LiveBody {
                html,
                query: self.columns.query(query(&self.list, BTreeMap::new())),
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.update.subscription()]
    }
}
