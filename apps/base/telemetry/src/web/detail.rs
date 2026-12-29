//! One machine's values, and one value over time.
use super::{instant, machine_badge, measurement, render, view, Pages, INDEX, PAGE_SIZES};
use crate::records::READINGS_MAX;
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, ActionLink, BackLink, BuiltinColumn, Card, Chart, ChartKind, ColumnsOutcome, Fact,
    Facts, FilterToolbar, FlexRow, FlexTable, Header, Html, ListColumns, ListSpec, ListState,
    Pagination, RecordLink, Series, TableEmpty, ToolbarControl,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/telemetry",
    static METRICS = bilibi_table_columns::TableColumns::new("base_telemetry_metrics")
        .labels(&[("datatype", "Sparkplug type")])
        .shown(&[("unit", "value"), ("number", "value"), ("at", "updated")])
        .exclude(&[("machine_id", "Every row is of the machine this page shows")]);
}

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 50,
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("machine value list spec")
});

/// The events both lists answer.
async fn list_event(
    db: &mut Db,
    scope: &Scope,
    state: &mut ListState,
    columns: &mut KeptColumns,
    value: &Value,
) -> Result<()> {
    match value
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)?
    {
        "filters" => state.apply_filters(
            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                .map_err(Error::refused)?,
        ),
        "page" => state.put_page(value.get("page").and_then(Value::as_str)),
        "grid" => {
            let posted = params::string_values_checked(value, params::FIELD_LIMIT)
                .map_err(Error::refused)?;
            if matches!(
                columns.handle(db, scope, &posted).await,
                ColumnsOutcome::Sort(_)
            ) {
                return Err(Error::Invalid);
            }
        }
        _ => return Err(Error::Invalid),
    }
    Ok(())
}

/// The state both pages keep between events.
struct List {
    state: ListState,
    columns: KeptColumns,
    rows: usize,
}

impl List {
    fn parse(query: &HashMap<String, String>, columns: KeptColumns) -> Result<Self> {
        Ok(Self {
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            rows: 0,
        })
    }

    async fn input(&mut self, db: &mut Db, scope: &Scope, input: LiveInput<'_>) -> Result<()> {
        match input {
            LiveInput::Refresh => {}
            LiveInput::Params(values) => {
                self.state = ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                self.columns.at_address(values);
            }
            LiveInput::Event(value) => {
                list_event(db, scope, &mut self.state, &mut self.columns, value).await?
            }
        }
        Ok(())
    }

    fn body(&self, html: String) -> LiveBody {
        let mut query = self.state.to_params();
        query.extend(self.columns.params());
        LiveBody {
            html,
            query,
            rows: self.rows,
            ..LiveBody::default()
        }
    }
}

fn header(title: &str, back: &str, back_title: &str) -> Result<Html> {
    render(Header {
        title: Html::text(title),
        title_actions: Html::EMPTY,
        subtitle: "",
        actions: render(BackLink {
            href: back,
            id: "telemetry-back",
            title: back_title,
            class: "",
        })?,
    })
}

pub(super) struct MachinePage {
    pages: Pages,
    id: i64,
    framed: bool,
    list: List,
    pub(super) title: String,
}

impl MachinePage {
    pub(super) fn new(
        pages: Pages,
        id: i64,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        // columns: METRICS
        let columns = ListColumns::mount(
            "telemetry-metrics",
            vec![
                BuiltinColumn::new("name", "Name"),
                BuiltinColumn::new("value", "Value"),
                BuiltinColumn::new("updated", "Updated"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::later(
            pages.views.clone(),
            "base-telemetry-metrics",
            columns,
            query,
        );
        Ok(Self {
            pages,
            id,
            framed,
            list: List::parse(query, columns)?,
            title: String::new(),
        })
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.list.columns.ready(db, scope).await?;
        let telemetry = self.pages.telemetry.clone();
        let client = db.get().await?;
        let display = self.pages.context(&**client, scope).await?;
        let machine = telemetry.machine(&**client, scope, self.id).await?;
        let metrics = telemetry.metrics(&**client, scope, self.id).await?;
        self.title = machine.name().to_owned();
        let mut facts = vec![
            Fact {
                title: "Status",
                id: "telemetry-fact-status",
                value: machine_badge(machine.status)?,
            },
            Fact {
                title: "Group",
                id: "telemetry-fact-group",
                value: Html::text(&machine.group),
            },
        ];
        if !machine.device.is_empty() {
            facts.push(Fact {
                title: "Edge node",
                id: "telemetry-fact-node",
                value: Html::text(&machine.node),
            });
        }
        facts.push(Fact {
            title: "Broker",
            id: "telemetry-fact-broker",
            value: render(ActionLink {
                id: "telemetry-machine-broker-link",
                icon: "forward",
                title: "Open Brokers",
                href: &format!("{INDEX}?tab=brokers"),
                body: Html::text(&machine.broker),
                ..ActionLink::default()
            })?,
        });
        facts.push(Fact {
            title: "Last data",
            id: "telemetry-fact-seen",
            value: instant(&display, machine.last_seen_at)?,
        });
        let mut parts = vec![
            header(&self.title, INDEX, "Machines")?,
            render(Card {
                id: "telemetry-machine-card",
                body: render(Facts {
                    id: "telemetry-machine-facts",
                    items: facts,
                })?,
                ..Card::default()
            })?,
        ];
        let form = self.list.state.filters_form();
        parts.push(render(FilterToolbar::new(
            "telemetry-metric-filters",
            vec![ToolbarControl::search(
                "telemetry-metric-search",
                "search",
                "Search values",
                &form["search"],
                "Name",
            )],
        ))?);
        let found: Vec<_> = metrics
            .into_iter()
            .filter(|metric| bilibi_ui::matches_search(&self.list.state.search, &[&metric.name]))
            .collect();
        let page = self.list.state.paginate(&found);
        let (shown, counts) = (page.entries, page.counts);
        self.list.rows = shown.len();
        let mut rows = Vec::with_capacity(shown.len());
        for metric in shown {
            let key = metric.id.to_string();
            rows.push(
                FlexRow::new(key.clone())
                    .slot(
                        "name",
                        render(RecordLink {
                            workspace: self.framed,
                            kind: "base/telemetry",
                            record_id: &key,
                            href: &format!("{INDEX}/metrics/{key}"),
                            class: "font-medium text-ink-strong hover:underline",
                            body: Html::text(&metric.name),
                        })?,
                    )
                    .slot(
                        "value",
                        Html::text(&measurement(
                            metric.value.as_deref(),
                            metric.datatype,
                            &metric.unit,
                        )),
                    )
                    .slot(
                        "updated",
                        match metric.at {
                            Some(at) => instant(&display, at)?,
                            None => Html::text("—"),
                        },
                    ),
            );
        }
        METRICS
            .load(
                db,
                scope,
                &mut self.list.columns,
                shown.iter().map(|metric| metric.id),
            )
            .await?;
        let mut table = FlexTable::new("telemetry-metrics", self.list.columns.flex_columns(), rows)
            .pagination(Pagination::new(
                "telemetry-metrics-pagination",
                counts,
                &PAGE_SIZES,
            ))
            .phone_columns(&["name", "value"]);
        self.list.columns.apply_to(&mut table);
        table.caption = "Values";
        table.framed = false;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.list.state.search.trim().is_empty() {
                    "This machine has not reported any value."
                } else {
                    "No value matches this search."
                },
            )));
        }
        parts.push(render(Card {
            id: "telemetry-metrics-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        view("telemetry-machine-page", &None, parts)
    }
}

pub(super) struct MetricPage {
    pages: Pages,
    id: i64,
    list: List,
    pub(super) title: String,
}

impl MetricPage {
    pub(super) fn new(pages: Pages, id: i64, query: &HashMap<String, String>) -> Result<Self> {
        // no table: a reading is only its time and its value, both shown
        let columns = ListColumns::mount(
            "telemetry-readings",
            vec![
                BuiltinColumn::new("at", "Time"),
                BuiltinColumn::new("value", "Value"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::later(
            pages.views.clone(),
            "base-telemetry-readings",
            columns,
            query,
        );
        Ok(Self {
            pages,
            id,
            list: List::parse(query, columns)?,
            title: String::new(),
        })
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.list.columns.ready(db, scope).await?;
        let telemetry = self.pages.telemetry.clone();
        let client = db.get().await?;
        let display = self.pages.context(&**client, scope).await?;
        let (metric, machine) = telemetry.metric(&**client, scope, self.id).await?;
        let readings = telemetry
            .readings(&**client, scope, self.id, None, None, READINGS_MAX)
            .await?;
        let points = telemetry.last_day(&**client, scope, self.id).await?;
        self.title = format!("{} · {}", machine.name(), metric.name);
        let mut parts = vec![header(
            &self.title,
            &format!("{INDEX}/{}", machine.id),
            machine.name(),
        )?];
        if points.len() > 1 {
            let mut categories = Vec::with_capacity(points.len());
            for point in &points {
                categories.push(
                    jiff::Timestamp::try_from(point.at)
                        .map_err(|_| Error::Internal)?
                        .to_string(),
                );
            }
            let name = if metric.unit.is_empty() {
                metric.name.clone()
            } else {
                format!("{} ({})", metric.name, metric.unit)
            };
            let chart = Chart::with_clock(
                "telemetry-trend",
                "Last 24 hours",
                ChartKind::Line,
                categories,
                vec![Series {
                    name,
                    values: points.iter().map(|point| Some(point.average)).collect(),
                }],
                display.mode.as_str(),
                &display.timezone,
            );
            parts.push(render(Card {
                id: "telemetry-trend-card",
                body: render(chart)?,
                ..Card::default()
            })?);
        }
        let page = self.list.state.paginate(&readings);
        let (shown, counts) = (page.entries, page.counts);
        self.list.rows = shown.len();
        let mut rows = Vec::with_capacity(shown.len());
        for (index, reading) in shown.iter().enumerate() {
            rows.push(
                FlexRow::new(format!("reading-{index}"))
                    .slot("at", instant(&display, reading.at)?)
                    .slot(
                        "value",
                        Html::text(&measurement(
                            reading.value.as_deref(),
                            metric.datatype,
                            &metric.unit,
                        )),
                    ),
            );
        }
        let mut table =
            FlexTable::new("telemetry-readings", self.list.columns.flex_columns(), rows)
                .pagination(Pagination::new(
                    "telemetry-readings-pagination",
                    counts,
                    &PAGE_SIZES,
                ))
                .phone_table();
        self.list.columns.apply_to(&mut table);
        table.event = "";
        table.caption = "Readings";
        table.framed = false;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No reading is kept for this value.",
            )));
        }
        parts.push(render(Card {
            id: "telemetry-readings-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        view("telemetry-metric-page", &None, parts)
    }
}

impl LiveState<Scope, Error> for MachinePage {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.telemetry.subscribe()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.list
                .input(request.db, request.scope, request.input)
                .await?;
            let html = self.render(request.db, request.scope).await?;
            Ok(self.list.body(html))
        })
    }
}

impl LiveState<Scope, Error> for MetricPage {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.telemetry.subscribe()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.list
                .input(request.db, request.scope, request.input)
                .await?;
            let html = self.render(request.db, request.scope).await?;
            Ok(self.list.body(html))
        })
    }
}
