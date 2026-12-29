//! `/consent/suppressions`: every address and person not contacted on a
//! channel, with search, channel, reason and active or lifted filters in
//! the address, and Lift after a confirmation.
use super::{event, lift, render, subject, LiftDraft, Pages};
use crate::{Channel, Reason, State, Suppression, SuppressionFilter, MANAGE};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_records::Reference;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, list_state::InvalidPageSize, list_state::FILTERS_FORM, page::*, params, BuiltinColumn,
    Button, Card, ColumnsOutcome, EmptyState, Filter as ListFilter, FilterToolbar, FlashGroup,
    FlexRow, FlexTable, Header, Html, IconButton, ListColumns, ListSpec, ListState, PageCounts,
    Pagination, StatusKind, TableEmpty, ToolbarControl, NO_FLASH,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/consent",
    static SUPPRESSIONS = bilibi_table_columns::TableColumns::new("core_consent_suppressions")
        .labels(&[
            ("erased_at", "Details erased"),
            ("lift_reason", "Why it was lifted"),
            ("lifted_by", "Lifted by"),
            ("lifted_principal", "Lifted by program"),
        ])
        .references(&[("person_id", "persons")])
        .shown(&[
            ("address", "subject"),
            ("person_id", "subject"),
            ("company_id", "company"),
            ("suppressed_at", "suppressed"),
            ("lifted_at", "lifted"),
        ]);
}

/// The line under the page title, shared with `Page::description` so page search matches it.
pub(super) const DESCRIPTION: &str =
    "Addresses and people not contacted on a channel after a hard bounce, a complaint or an unsubscribe.";
const SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    let mut channels = vec!["all"];
    channels.extend(Channel::SENDING.iter().map(|c| c.code()));
    let mut reasons = vec!["all"];
    reasons.extend(Reason::ALL.iter().map(|r| r.code()));
    ListSpec {
        sortable: BTreeMap::new(),
        page_sizes: SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            ("channel".into(), ListFilter::one_of(&channels, "all")),
            ("reason".into(), ListFilter::one_of(&reasons, "all")),
            (
                "state".into(),
                ListFilter::one_of(&["active", "lifted", "all"], "active"),
            ),
            ("company".into(), ListFilter::string("")),
        ]),
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("suppression list spec")
});

fn columns() -> Result<ListColumns> {
    // columns: SUPPRESSIONS
    ListColumns::mount(
        "consent-suppressions",
        vec![
            BuiltinColumn::new("subject", "Address or person"),
            BuiltinColumn::new("company", "Company"),
            BuiltinColumn::new("channel", "Channel"),
            BuiltinColumn::new("reason", "Reason"),
            BuiltinColumn::new("suppressed", "Suppressed"),
            BuiltinColumn::new("evidence", "Evidence"),
            BuiltinColumn::new("lifted", "Lifted"),
        ],
    )
    .map_err(|_| Error::Internal)
}

fn instant(display: &DisplayContext, at: jiff::Timestamp) -> bilibi_ui::flex_table::Instant {
    let r = display.render(at, Format::DateTime, Precision::Minute);
    bilibi_ui::flex_table::Instant::new(&r.iso, &r.text, &r.company, &r.utc, r.mode.as_str())
}

pub(crate) struct Index {
    pages: Pages,
    list: ListState,
    columns: KeptColumns,
    framed: bool,
    confirm: Option<LiftDraft>,
    flash: Option<(StatusKind, String)>,
    company_names: HashMap<i64, String>,
}
impl Index {
    pub fn new(pages: Pages, query: &HashMap<String, String>, framed: bool) -> Result<Self> {
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-consent-suppressions",
            columns()?,
            query,
        );
        Ok(Self {
            pages,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            framed,
            confirm: None,
            flash: None,
            company_names: HashMap::new(),
        })
    }
    fn filter(&self) -> SuppressionFilter {
        SuppressionFilter {
            search: self.list.search.trim().chars().take(200).collect(),
            channel: Channel::parse(&self.list.filters["channel"]),
            reason: Reason::parse(&self.list.filters["reason"]),
            state: match self.list.filters["state"].as_str() {
                "lifted" => State::Lifted,
                "all" => State::All,
                _ => State::Active,
            },
            page: self.list.page as i64,
            page_size: self.list.page_size as i64,
        }
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "filters" => {
                let filters = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&filters);
            }
            "clear" => {
                self.list.apply_filters(&HashMap::from([
                    ("search".into(), String::new()),
                    ("channel".into(), "all".into()),
                    ("reason".into(), "all".into()),
                    ("state".into(), "all".into()),
                    ("company".into(), String::new()),
                ]));
            }
            "page" => self
                .list
                .put_page(value.get("page").and_then(Value::as_str)),
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let ColumnsOutcome::Sort(key) = self.columns.handle(db, scope, &values).await {
                    self.list.next_sort(&key);
                }
            }
            "request_lift" => {
                let id = value["id"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                if !self.pages.consent.may(db, scope, MANAGE).await? {
                    self.flash =
                        Some((StatusKind::Error, bilibi_ui::forbidden("lift suppressions")));
                    return Ok(());
                }
                let suppression = self.pages.consent.suppression_held(db, scope, id).await?;
                let name = match suppression.contact.person {
                    Some(person) => self
                        .pages
                        .records
                        .resolve(
                            db,
                            scope,
                            &[Reference::new("person", person.get().to_string())],
                        )
                        .await?
                        .into_iter()
                        .next()
                        .and_then(|r| r.label),
                    None => None,
                };
                let name = name.unwrap_or_else(|| subject(&suppression));
                self.confirm = Some(LiftDraft::new(&suppression, name));
            }
            "lift_reason" => {
                if let Some(draft) = &mut self.confirm {
                    draft.accept(value);
                }
            }
            "cancel_lift" => self.confirm = None,
            "confirm_lift" => {
                let Some(draft) = &mut self.confirm else {
                    return Ok(());
                };
                let Some(reason) = draft.ready() else {
                    return Ok(());
                };
                let outcome = lift(db, &self.pages, scope, credential, draft, &reason).await?;
                self.confirm = None;
                self.flash = Some(match outcome {
                    Ok(message) => (StatusKind::Success, message),
                    Err(message) => (StatusKind::Error, message),
                });
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn row(
        &self,
        display: &DisplayContext,
        suppression: &Suppression,
        person: Option<&bilibi_records::Resolved>,
        names: &HashMap<i64, String>,
        manage: bool,
    ) -> Result<FlexRow> {
        let id = suppression.id.to_string();
        let subject = match person {
            Some(resolved) => {
                render(resolved.pill(format!("consent-suppression-{id}-person"), self.framed))?
            }
            None => Html::text(&subject(suppression)),
        };
        let lifted = match suppression.lifted_at {
            Some(at) => {
                let by = suppression
                    .lifted_by
                    .and_then(|user| names.get(&user).cloned())
                    .or_else(|| suppression.lifted_principal.clone())
                    .unwrap_or_default();
                let mut value =
                    super::when(display, &format!("consent-suppression-{id}-lifted-at"), at)?;
                value.push(&Html::text(&format!(
                    " by {by}: {}",
                    suppression.lift_reason.as_deref().unwrap_or_default()
                )));
                value
            }
            None => Html::text("—"),
        };
        let mut row = FlexRow::new(&id)
            .slot("subject", subject)
            .slot(
                "company",
                Html::text(
                    self.company_names
                        .get(&suppression.company_id)
                        .map(String::as_str)
                        .unwrap_or("—"),
                ),
            )
            .slot("channel", Html::text(suppression.channel.label()))
            .slot("reason", Html::text(suppression.reason.label()))
            .slot(
                "evidence",
                Html::text(suppression.evidence.as_deref().unwrap_or("—")),
            )
            .slot("lifted", lifted);
        row.cells.insert(
            "suppressed".into(),
            bilibi_ui::flex_table::Cell::instant(instant(display, suppression.suppressed_at)),
        );
        if manage && suppression.lifted_at.is_none() {
            row.actions.push(&render(IconButton {
                id: &format!("consent-suppression-lift-{id}"),
                event: "request_lift",
                name: "id",
                value: &id,
                ..IconButton::new("lock-open", "Lift")
            })?);
        }
        row.dom_id = Some(format!("consent-suppression-{id}"));
        Ok(row)
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let client = db.get().await?;
        let named =
            bilibi_company::work_companies(&**client, scope, &[crate::SUPPRESSIONS_VIEW]).await?;
        let can_manage_desks = named.is_empty()
            && bilibi_authz::holds_proof(&**client, scope, bilibi_user::DESK_MANAGE).await?
            && bilibi_authz::holds_proof(&**client, scope, bilibi_user::LIST).await?;
        self.company_names = named
            .iter()
            .map(|company| (company.id.get(), company.name.clone()))
            .collect();
        let company = self
            .list
            .filters
            .get("company")
            .and_then(|value| value.parse().ok())
            .filter(|id| self.company_names.contains_key(id));
        let (rows, total) = if !named.is_empty() {
            let display = self.pages.display(db, scope).await?;
            let mut page = self
                .pages
                .consent
                .suppressions_reached(db, scope, company, &self.filter())
                .await?;
            let total_pages = (page.total.max(0) as u64).div_ceil(self.list.page_size);
            if self.list.clamp_to_last_page(total_pages, true) {
                page = self
                    .pages
                    .consent
                    .suppressions_reached(db, scope, company, &self.filter())
                    .await?;
            }
            let people: Vec<Reference> = page
                .entries
                .iter()
                .filter_map(|s| s.contact.person)
                .map(|p| Reference::new("person", p.get().to_string()))
                .collect();
            let named = self.pages.records.resolve(db, scope, &people).await?;
            let mut named = named.iter();
            let users: Vec<i64> = page.entries.iter().filter_map(|s| s.lifted_by).collect();
            let names = self.pages.names(db, scope, &users).await?;
            let manage = self.pages.consent.may(db, scope, MANAGE).await?;
            let _ = self.columns.load(&page.entries, |s| s.id.to_string());
            let mut rows = Vec::with_capacity(page.entries.len());
            for suppression in &page.entries {
                let person = suppression
                    .contact
                    .person
                    .and_then(|_| named.next())
                    .filter(|r| r.label.is_some());
                rows.push(self.row(&display, suppression, person, &names, manage)?);
            }
            (rows, page.total.max(0) as u64)
        } else {
            self.confirm = None;
            let _ = self
                .columns
                .load(&[] as &[Suppression], |s| s.id.to_string());
            (Vec::new(), 0)
        };
        let row_count = rows.len();

        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                _ => flash.error = message,
            }
        }
        let mut body = render(FlashGroup {
            id: "consent-suppressions-flash",
            flash,
        })?;
        body.push(&render(Header {
            title: Html::text("Do not contact"),
            subtitle: DESCRIPTION,
            ..Header::default()
        })?);
        let form = self.list.filters_form();
        let mut company_choices = vec![("All companies".to_owned(), String::new())];
        company_choices.extend(
            named
                .iter()
                .map(|company| (company.name.clone(), company.id.get().to_string())),
        );
        let mut channels = vec![("All channels".to_owned(), "all".to_owned())];
        channels.extend(
            Channel::SENDING
                .iter()
                .map(|c| (c.label().to_owned(), c.code().to_owned())),
        );
        let mut reasons = vec![("All reasons".to_owned(), "all".to_owned())];
        reasons.extend(
            Reason::ALL
                .iter()
                .map(|r| (r.label().to_owned(), r.code().to_owned())),
        );
        body.push(&render(FilterToolbar::new(
            "consent-suppressions-filters",
            vec![
                ToolbarControl::search(
                    "consent-suppressions-search",
                    "search",
                    "Search suppressions",
                    &form["search"],
                    "Search by address or person ID...",
                ),
                ToolbarControl::select(
                    "consent-suppressions-company",
                    "company",
                    "Company",
                    &form["company"],
                    choices(&company_choices),
                ),
                ToolbarControl::select(
                    "consent-suppressions-channel",
                    "channel",
                    "Channel",
                    &form["channel"],
                    choices(&channels),
                ),
                ToolbarControl::select(
                    "consent-suppressions-reason",
                    "reason",
                    "Reason",
                    &form["reason"],
                    choices(&reasons),
                ),
                ToolbarControl::select(
                    "consent-suppressions-state",
                    "state",
                    "Active or lifted",
                    &form["state"],
                    choices(&[
                        ("Active", "active"),
                        ("Lifted", "lifted"),
                        ("Active and lifted", "all"),
                    ]),
                ),
            ],
        ))?);
        let counts = PageCounts::new(self.list.page, self.list.page_size, total);
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        SUPPRESSIONS.load(db, scope, &mut self.columns, ids).await?;
        let mut table =
            FlexTable::new("consent-suppressions", self.columns.flex_columns(), rows).pagination(
                Pagination::new("consent-suppressions-pagination", counts, &SIZES),
            );
        table.event = "grid";
        self.columns.apply_to(&mut table);
        table.caption = "Do not contact";
        table.actions = true;
        table.framed = false;
        if row_count == 0 {
            if named.is_empty() {
                let mut empty = EmptyState::missing(
                    "No desk",
                    if can_manage_desks {
                        "Assign a desk in Users to view company suppressions."
                    } else {
                        "Ask your administrator for a desk to view company suppressions."
                    },
                )
                .id("consent-suppressions-no-desk");
                if can_manage_desks {
                    empty = empty.action(render(Button {
                        id: "consent-suppressions-users",
                        href: "/users",
                        body: Html::text("Open Users"),
                        ..Button::default()
                    })?);
                }
                table.empty = Some(TableEmpty::State(empty));
            } else {
                let filtered = !self.list.search.trim().is_empty()
                    || self.list.filters["channel"] != "all"
                    || self.list.filters["reason"] != "all"
                    || !self.list.filters["company"].is_empty()
                    || self.list.filters["state"] == "lifted";
                table.empty = Some(TableEmpty::State(if filtered {
                    let clear = render(Button {
                        id: "consent-suppressions-clear",
                        button_type: "button",
                        event: "clear",
                        body: Html::text("Clear filters"),
                        ..Button::default()
                    })?;
                    EmptyState::missing(
                        "No suppressions match",
                        "Clear the filters to see every suppression, lifted ones included.",
                    )
                    .action(clear)
                } else if self.list.filters["state"] == "active" {
                    EmptyState::missing("No active suppressions", "")
                } else {
                    EmptyState::missing("No suppressions yet", "")
                }));
            }
        }
        body.push(&render(Card {
            id: "consent-suppressions-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        if let Some(draft) = &self.confirm {
            body.push(&draft.render("consent-suppressions-lift")?);
        }
        let html = render(bilibi_ui::Page {
            id: "consent-suppressions",
            body,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        Ok(LiveBody {
            html,
            query: self.columns.query(self.list.to_params()),
            rows: row_count,
            ..LiveBody::default()
        })
    }
}
impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.columns.at_address(query);
                    self.list =
                        ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
                }
                LiveInput::Event(value) => {
                    self.handle(request.db, request.scope, request.credential, value)
                        .await?;
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
