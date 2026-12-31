//! `/system/machines`: the machines that report, and the brokers they report
//! through.
mod brokers;

use super::{clear_flash, instant, machine_badge, render, view, Flash, Pages, INDEX, PAGE_SIZES};
use crate::{records::MachineList, Broker, BrokerStatus, Machine, MANAGE};
use bilibi_authz::{effective_capabilities, in_operator_tenant};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, BuiltinColumn, Button, ButtonVariant, Card, ColumnsOutcome, ConfirmDialog,
    ConfirmPhrase, CreateButton, EmptyState, FilterToolbar, FlexRow, FlexTable, Header, Html,
    ListColumns, ListSpec, ListState, PageCounts, Pagination, RecordLink, SortDir, Tab, TableEmpty,
    Tabs, ToolbarControl,
};
use brokers::{broker_columns, Draft};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

const GLOBAL_SETTINGS_MANAGE: &str = "base.settings.global.manage";

bilibi_table_columns::table_columns! { "base/telemetry",
    static MACHINES = bilibi_table_columns::TableColumns::new("base_telemetry_machines")
        .labels(&[("born_at", "Came online"), ("died_at", "Went offline")])
        .shown(&[
            ("broker_id", "broker"),
            ("device_id", "machine"),
            ("node_id", "machine"),
            ("group_id", "group"),
            ("online", "status"),
            ("last_seen_at", "last_seen"),
        ]);
}
bilibi_table_columns::table_columns! { "base/telemetry",
    static BROKERS = bilibi_table_columns::TableColumns::new("base_telemetry_brokers")
        .labels(&[("history_days", "Days kept"), ("username", "User name"), ("tls", "TLS")])
        .shown(&[
            ("host", "address"),
            ("port", "address"),
            ("connected", "status"),
            ("enabled", "status"),
            ("last_error", "status"),
            ("last_message_at", "last_message"),
        ])
        .exclude(&[
            ("removed_at", "A removed broker is not listed"),
            ("password_sealed", "Holds a secret"),
            ("readings", "Counted for the history limit"),
            ("heard_at", "The listener's own heartbeat"),
        ]);
}

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        sortable: BTreeMap::from([
            ("machine".into(), SortDir::Asc),
            ("group".into(), SortDir::Asc),
            ("broker".into(), SortDir::Asc),
            ("last_seen".into(), SortDir::Desc),
        ]),
        default_sort: Some("machine".into()),
        filters: BTreeMap::from([(
            "tab".into(),
            bilibi_ui::Filter::one_of(&["machines", "brokers"], "machines"),
        )]),
        omit_blank: vec!["search".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("machine list spec")
});

pub(super) struct Index {
    pages: Pages,
    framed: bool,
    state: ListState,
    machines: KeptColumns,
    brokers: KeptColumns,
    rows: usize,
    draft: Option<Draft>,
    delete: Option<Broker>,
    phrase_error: String,
    flash: Flash,
}

fn machine_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("machine", "Machine").sortable("machine"),
        BuiltinColumn::new("group", "Group").sortable("group"),
        BuiltinColumn::new("status", "Status"),
        BuiltinColumn::new("values", "Values").right(),
        BuiltinColumn::new("last_seen", "Last data").sortable("last_seen"),
        BuiltinColumn::new("broker", "Broker").sortable("broker"),
    ]
}

impl Index {
    pub(super) fn new(pages: Pages, query: &HashMap<String, String>, framed: bool) -> Result<Self> {
        // columns: MACHINES
        let machines = ListColumns::mount("telemetry-machines", machine_columns())
            .map_err(|_| Error::Internal)?;
        let machines = KeptColumns::later(
            pages.views.clone(),
            "base-telemetry-machines",
            machines,
            query,
        );
        // columns: BROKERS
        let brokers = ListColumns::mount("telemetry-brokers", broker_columns())
            .map_err(|_| Error::Internal)?;
        let brokers = KeptColumns::later(
            pages.views.clone(),
            "base-telemetry-brokers",
            brokers,
            query,
        )
        .prefixed("broker_");
        Ok(Self {
            pages,
            framed,
            state: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            machines,
            brokers,
            rows: 0,
            draft: None,
            delete: None,
            phrase_error: String::new(),
            flash: None,
        })
    }

    fn on_brokers(&self) -> bool {
        self.state
            .filters
            .get("tab")
            .is_some_and(|tab| tab == "brokers")
    }

    fn show(&mut self, tab: &str) {
        self.state.filters.insert("tab".into(), tab.into());
        self.state.search.clear();
        self.state.page = 1;
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => {
                let posted = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let columns = if self.on_brokers() {
                    &mut self.brokers
                } else {
                    &mut self.machines
                };
                if let ColumnsOutcome::Sort(key) = columns.handle(db, scope, &posted).await {
                    if !self.state.next_sort(&key) {
                        return Err(Error::Invalid);
                    }
                }
            }
            "clear-flash" => clear_flash(&mut self.flash, get("key")),
            _ => return self.broker_event(db, scope, credential, value).await,
        }
        Ok(())
    }

    pub(super) async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.machines.ready(db, scope).await?;
        self.brokers.ready(db, scope).await?;
        let telemetry = self.pages.telemetry.clone();
        let client = db.get().await?;
        let held = effective_capabilities(&**client, scope).await?;
        let manages = held.contains(MANAGE);
        // Who may open the installation's connector settings.
        let allows = held.contains(GLOBAL_SETTINGS_MANAGE)
            && in_operator_tenant(&**client, scope.tenant()).await?;
        let display = self.pages.context(&**client, scope).await?;
        let brokers = telemetry.brokers(&**client, scope).await?;
        let delete_machines = if let Some(broker) = &self.delete {
            telemetry
                .broker_machine_count(&**client, scope, broker.id)
                .await?
        } else {
            0
        };
        let on_brokers = self.on_brokers() && !brokers.is_empty();
        let mut actions = Html::EMPTY;
        if manages && on_brokers {
            actions = render(CreateButton {
                noun: "Broker",
                id: "telemetry-broker-new",
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?;
        }
        let mut parts = vec![render(Header {
            title: Html::text("Machines"),
            title_actions: Html::EMPTY,
            subtitle: "",
            actions,
        })?];
        if brokers.is_empty() {
            self.rows = 0;
            let mut empty = EmptyState::missing(
                "No machine data yet",
                "Add the MQTT broker your machines publish to.",
            );
            empty.id = "telemetry-empty".into();
            if manages {
                empty.action = render(Button {
                    id: "telemetry-broker-first",
                    event: "new",
                    button_type: "button",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Add broker"),
                    ..Button::default()
                })?;
            }
            parts.push(render(Card {
                id: "telemetry-empty-card",
                body: render(empty)?,
                ..Card::default()
            })?);
        } else {
            let address = |tab: &str| {
                let query = if tab == "brokers" {
                    HashMap::from([("tab".to_owned(), tab.to_owned())])
                } else {
                    HashMap::new()
                };
                params::address(INDEX, &query)
            };
            let (machines_href, brokers_href) = (address("machines"), address("brokers"));
            parts.push(render(Tabs {
                id: "telemetry-tabs",
                label: "Machines and brokers",
                class: "ui-before",
                tabs: vec![
                    Tab {
                        id: "telemetry-tab-machines",
                        ..Tab::patch(&machines_href, "Machines", !on_brokers)
                    },
                    Tab {
                        id: "telemetry-tab-brokers",
                        ..Tab::patch(&brokers_href, "Brokers", on_brokers)
                    },
                ],
            })?);
            if on_brokers {
                parts.push(
                    self.broker_table(db, scope, &brokers, &display, manages, allows)
                        .await?,
                );
            } else {
                // Nothing can arrive until one broker is connected.
                let stalled = !brokers.iter().any(|broker| {
                    matches!(
                        broker.status,
                        BrokerStatus::Connected | BrokerStatus::Limited(_)
                    )
                });
                let check = stalled.then_some(brokers_href.as_str());
                self.machine_table(db, scope, &display, check, &mut parts)
                    .await?;
            }
        }
        if let Some(broker) = &self.delete {
            let days = if broker.history_days == 1 {
                "1 day".to_owned()
            } else {
                format!("{} days", broker.history_days)
            };
            let detail = match delete_machines {
                0 => format!(
                    "Deletes saved history kept up to {days} for this broker, and cannot be restored."
                ),
                1 => format!(
                    "Deletes 1 machine and readings kept up to {days}, and cannot be restored."
                ),
                n => format!(
                    "Deletes {n} machines and readings kept up to {days}, and cannot be restored."
                ),
            };
            parts.push(
                ConfirmDialog {
                    id: "telemetry-broker-delete",
                    consequence: &format!("Delete “{}”?", broker.name),
                    detail: &detail,
                    confirm: "Delete",
                    working: "Deleting…",
                    confirm_event: "remove",
                    cancel_event: "cancel_remove",
                }
                .typed(
                    &ConfirmPhrase::new(
                        "telemetry-broker-delete-phrase",
                        bilibi_tenancy::deletion_phrase(&broker.name),
                    )
                    .error(&self.phrase_error),
                )
                .map_err(|_| Error::Internal)?,
            );
        } else if let Some(draft) = &self.draft {
            parts.push(self.dialog(draft)?);
        }
        view("telemetry-page", &self.flash, parts)
    }

    async fn machine_table(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        display: &DisplayContext,
        // Where to look when no broker is connected.
        check: Option<&str>,
        parts: &mut Vec<Html>,
    ) -> Result<()> {
        let telemetry = self.pages.telemetry.clone();
        let form = self.state.filters_form();
        parts.push(render(FilterToolbar::new(
            "telemetry-filters",
            vec![ToolbarControl::search(
                "telemetry-search",
                "search",
                "Search machines",
                &form["search"],
                "Machine, group or broker",
            )],
        ))?);
        let client = db.get().await?;
        let search = self.state.search.clone();
        let sort = self.state.sort_by.clone().unwrap_or_default();
        let descending = self.state.sort_dir == Some(SortDir::Desc);
        let window = |limit: u64, offset: u64| MachineList {
            search: &search,
            sort: &sort,
            descending,
            limit: limit as i64,
            offset: offset as i64,
        };
        let asked = self.state.window();
        let (mut machines, mut total) = telemetry
            .machines(&**client, scope, window(asked.page_size, asked.offset))
            .await?;
        // A page past the end moves back to the last one.
        if self.state.clamp_total(total as u64) {
            let asked = self.state.window();
            (machines, total) = telemetry
                .machines(&**client, scope, window(asked.page_size, asked.offset))
                .await?;
        }
        let counts = PageCounts::new(self.state.page, self.state.page_size, total as u64);
        self.rows = machines.len();
        let mut rows = Vec::with_capacity(machines.len());
        for machine in &machines {
            rows.push(self.machine_row(machine, display)?);
        }
        MACHINES
            .load(
                db,
                scope,
                &mut self.machines,
                machines.iter().map(|machine| machine.id),
            )
            .await?;
        let mut table = FlexTable::new("telemetry-machines", self.machines.flex_columns(), rows)
            .sorted(self.state.sort_by.as_deref(), self.state.sort_dir)
            .pagination(Pagination::new(
                "telemetry-machines-pagination",
                counts,
                &PAGE_SIZES,
            ))
            .phone_columns(&["machine", "status", "last_seen"]);
        self.machines.apply_to(&mut table);
        table.caption = "Machines";
        table.framed = false;
        if total == 0 {
            table.empty = Some(match check {
                _ if !search.trim().is_empty() => {
                    TableEmpty::Content(Html::text("No machine matches this search."))
                }
                None => {
                    TableEmpty::Content(Html::text("Machines appear here when they next report."))
                }
                Some(href) => {
                    let mut empty = EmptyState::missing("No broker is connected", "");
                    empty.id = "telemetry-no-broker-connected".into();
                    empty.action = render(Button {
                        id: "telemetry-check-brokers",
                        href,
                        body: Html::text("Check brokers"),
                        ..Button::default()
                    })?;
                    TableEmpty::State(empty)
                }
            });
        }
        parts.push(render(Card {
            id: "telemetry-machines-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(())
    }

    fn machine_row(&self, machine: &Machine, display: &DisplayContext) -> Result<FlexRow> {
        let key = machine.id.to_string();
        let group = if machine.device.is_empty() {
            machine.group.clone()
        } else {
            format!("{} / {}", machine.group, machine.node)
        };
        Ok(FlexRow::new(key.clone())
            .slot(
                "machine",
                render(RecordLink {
                    workspace: self.framed,
                    kind: "base/telemetry",
                    record_id: &key,
                    href: &format!("{INDEX}/{key}"),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(machine.name()),
                })?,
            )
            .slot("group", Html::text(&group))
            .slot("status", machine_badge(machine.status)?)
            .slot("values", Html::text(&machine.metrics.to_string()))
            .slot("last_seen", instant(display, machine.last_seen_at)?)
            .slot("broker", Html::text(&machine.broker)))
    }
}

impl LiveState<Scope, Error> for Index {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.telemetry.subscribe()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.machines.at_address(values);
                    self.brokers.at_address(values);
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            let mut query = self.state.to_params();
            query.extend(self.machines.params());
            query.extend(self.brokers.params());
            Ok(LiveBody {
                html,
                query,
                rows: self.rows,
                ..LiveBody::default()
            })
        })
    }
}
