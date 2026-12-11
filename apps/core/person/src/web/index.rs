use super::*;
use crate::{contributions::CREATE, PersonKind, Search};
use bilibi_grid::{Outcome, PageColumns};
use bilibi_records::Reference;
use bilibi_ui::{
    choices,
    list_state::{InvalidPageSize, ParamNames},
    lists::RecordLink,
    BuiltinColumn, Button, ButtonVariant, Card, CreateButton, EmptyState, Field, Filter,
    FilterToolbar, Header, InputKind, ListSpec, ListState, Pagination, Selection, SortDir,
    TableEmpty, ToolbarControl,
};
use serde_json::json;
use std::{collections::BTreeMap, sync::LazyLock};

const SIZES: [u64; 4] = [25, 50, 100, 300];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("name".into(), SortDir::Asc),
            ("code".into(), SortDir::Asc),
            ("kind".into(), SortDir::Asc),
            ("state".into(), SortDir::Asc),
            ("created_at".into(), SortDir::Desc),
        ]),
        default_sort: Some("name".into()),
        page_sizes: SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            (
                "kind".into(),
                Filter::one_of(&["all", "human", "agent"], "all"),
            ),
            (
                "retired".into(),
                Filter::one_of(&["active", "all"], "active"),
            ),
        ]),
        param_names: ParamNames {
            sort_by: "sort".into(),
            sort_dir: "dir".into(),
            ..ParamNames::default()
        },
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("person list spec")
});

pub(super) struct Index {
    pages: Pages,
    list: ListState,
    columns: PageColumns,
    masked: std::collections::HashSet<String>,
    framed: bool,
    /// Set while the new-contact dialog is open, including after `/contacts/new`.
    draft: Option<super::create::Draft>,
    /// Why the last Export or bulk update did not start, shown above the list.
    refused: Option<String>,
    /// The ticked contacts (issue 133), which `Selection::apply` keeps:
    /// by id, or every match less those unticked since; cleared when the
    /// filters or sort change.
    selection: Selection,
    /// The keys of the rows on screen, which the page tick takes.
    page_keys: Vec<String>,
    /// The field a bulk update sets while its dialog is open, and why the
    /// last try was refused.
    bulk: Option<(bilibi_bulk_data::Field, Option<String>)>,
    /// The tenant's custom fields the list offers as columns, sorts and
    /// filters, as last read.
    definitions: Vec<bilibi_custom_fields::Definition>,
}
/// The tenant's custom fields the list offers (the first of them).
async fn offered(db: &Db, scope: &Scope) -> Result<Vec<bilibi_custom_fields::Definition>> {
    let mut definitions = super::custom::active(db, scope).await?;
    definitions.truncate(super::custom::LIST_MAX);
    Ok(definitions)
}
/// The list's spec with these custom fields' sorts and filters.
fn spec(definitions: &[bilibi_custom_fields::Definition]) -> Result<Arc<ListSpec>> {
    super::custom::spec(&SPEC, definitions)
        .shared()
        .map_err(|_| Error::Internal)
}
/// The contact fields withheld from this reader: restricted and not masked. A
/// masked contact keeps its column and shows its partial value.
async fn withheld(
    client: &tokio_postgres::Client,
    scope: &Scope,
) -> Result<std::collections::HashSet<String>> {
    let masks = bilibi_authz::fields::masks_for(client, scope, "persons").await?;
    Ok(bilibi_authz::restrictions_for(client, scope, "persons")
        .await?
        .into_iter()
        .filter(|field| !masks.contains_key(field))
        .collect())
}
// Contact columns with discovered work details. Identity
// filters and URL sorts remain the approved Person model's additional controls.
// The tenant's custom fields are columns a person adds from the picker
// (`cf_<key>`), each sortable; none is shown by default.
fn columns(
    views: Arc<bilibi_grid::PageViews>,
    masked: &std::collections::HashSet<String>,
    definitions: &[bilibi_custom_fields::Definition],
) -> Result<PageColumns> {
    PageColumns::mount(
        views,
        "persons",
        [
            BuiltinColumn::new("name", "Name").sortable("name"),
            BuiltinColumn::new("code", "Code").sortable("code"),
            BuiltinColumn::new("email", "Email"),
            BuiltinColumn::new("phone", "Phone"),
        ]
        .into_iter()
        .filter(|column| !masked.contains(&column.id))
        .chain(definitions.iter().map(|definition| {
            let name = crate::custom::name(&definition.key);
            let column = BuiltinColumn::new(&name, &definition.label);
            if crate::custom::sortable(definition.kind) {
                column.sortable(&name)
            } else {
                column
            }
        }))
        .collect(),
    )
    .map(|columns| {
        columns.with_defaults(&[
            "name",
            "code",
            "work.work_email:list",
            "work.title:list",
            "work.company.name:list",
            "email",
            "phone",
        ])
    })
    .map_err(|_| Error::Internal)
}
impl Index {
    pub async fn new(
        db: &Db,
        pages: Pages,
        scope: &Scope,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let client = db.get().await?;
        let masked = withheld(client, scope).await?;
        let definitions = offered(db, scope).await?;
        let mut columns = columns(pages.views.clone(), &masked, &definitions)?;
        columns.from_params(db, scope, query).await?;
        let open = query.get("new").map(String::as_str) == Some("1")
            && pages.allowed(db, scope, CREATE).await?;
        Ok(Self {
            pages,
            list: ListState::parse(query, spec(&definitions)?).map_err(|_| Error::Internal)?,
            columns,
            masked,
            framed,
            draft: open.then(super::create::Draft::new),
            refused: None,
            selection: Selection {
                event: "select".into(),
                noun: "contacts".into(),
                ..Selection::default()
            },
            page_keys: Vec::new(),
            bulk: None,
            definitions,
        })
    }
    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.refresh_views(db, scope).await?;
        // The reads below share the unit's one connection (ADR 38).
        let masked = {
            let client = db.get().await?;
            withheld(client, scope).await?
        };
        // A field added, archived or renamed while the page is open: its
        // column, sort and filters follow, and a sort or filter on a field
        // the list no longer offers is dropped.
        let definitions = offered(db, scope).await?;
        let fields_changed = definitions != self.definitions;
        if fields_changed {
            self.list = ListState::parse(&self.list.to_params(), spec(&definitions)?)
                .map_err(|_| Error::Internal)?;
            self.definitions = definitions;
        }
        if masked != self.masked || fields_changed {
            let query = self.columns.params();
            self.columns = columns(self.pages.views.clone(), &masked, &self.definitions)?;
            self.columns.from_params(db, scope, &query).await?;
            self.masked = masked;
        }
        self.list.search = self.list.search.trim().chars().take(255).collect();
        let mut page = self.pages.persons.search(db, scope, &self.search()).await?;
        let total_pages = (page.total as u64).div_ceil(self.list.page_size);
        if self.list.clamp_to_last_page(total_pages, true) {
            page = self.pages.persons.search(db, scope, &self.search()).await?;
        }
        let keys: Vec<_> = page.entries.iter().map(|p| json!(p.id.get())).collect();
        let display = self.pages.display(db, scope).await?;
        // Pages hold 300 rows; Grid bounds each projection to 100
        // IDs. Compose the page from bounded batches without weakening that
        // shared query limit or dropping its walked columns on a large page.
        if keys.is_empty() {
            self.columns.load(db, scope, &[], &display).await?;
        } else {
            let mut rows = Vec::with_capacity(keys.len());
            for batch in keys.chunks(bilibi_grid::query::MAX_ROWS) {
                self.columns.load(db, scope, batch, &display).await?;
                rows.append(&mut self.columns.rows);
            }
            self.columns.rows = rows;
        }
        let mut actions = Html::EMPTY;
        // What the person may do in bulk, from one look at their grants and
        // the restrictions this page already read.
        let offers = {
            let client = db.get().await?;
            self.pages
                .bulk
                .offers(&**client, scope, EXPORT_TYPE, &self.masked)
                .await?
        };
        let (may_export, bulk_fields) = (offers.export, offers.fields);
        if may_export {
            actions.push(&render(Button {
                id: "persons-export",
                button_type: "button",
                event: "export",
                body: Html::text("Export CSV"),
                ..Button::default()
            })?);
        }
        let can_create = self.pages.allowed(db, scope, CREATE).await?;
        if can_create {
            actions.push(&render(CreateButton {
                noun: "Contact",
                id: "person-new",
                class: "text-xs",
                event: "new",
                button_type: "button",
                ..CreateButton::default()
            })?);
        }
        let mut body = render(Header {
            title: Html::text("Contacts"),
            actions,
            ..Header::default()
        })?;
        if let Some(refused) = &self.refused {
            body.push(&render(bilibi_ui::Alert {
                kind: bilibi_ui::StatusKind::Error,
                id: "persons-export-refused",
                class: "",
                body: Html::text(refused),
            })?);
        }
        let form = self.list.filters_form();
        let (_, custom_errors) = super::custom::conditions(&self.list.filters, &self.definitions);
        let custom_controls =
            super::custom::controls(db, scope, &self.definitions, &form, &custom_errors).await?;
        body.push(&render(FilterToolbar::new(
            "persons-filters",
            [
                ToolbarControl::search(
                    "persons-search",
                    "search",
                    "Search contacts",
                    &form["search"],
                    "Search by code, name, email, phone, role, or company...",
                ),
                ToolbarControl::select(
                    "persons-kind",
                    "kind",
                    "Kind",
                    &form["kind"],
                    choices(&[
                        ("All kinds", "all"),
                        ("Human only", "human"),
                        ("Agent only", "agent"),
                    ]),
                )
                .grid_field("persons.kind"),
                ToolbarControl::select(
                    "persons-retired",
                    "retired",
                    "Identity",
                    &form["retired"],
                    choices(&[("Current identities", "active"), ("Include retired", "all")]),
                ),
            ]
            .into_iter()
            .chain(custom_controls)
            .collect(),
        ))?);
        // Where a contact may go from here (issue 265): rows become draggable
        // and offer "Non-local actions" only when a page the person may use accepts one.
        let add_to = self.pages.records.add_to(db, scope, PERSON_KIND).await?;
        // Only the custom fields whose column is on screen are read and
        // drawn, with the display settings this render already resolved.
        let on_screen: Vec<_> = self
            .definitions
            .iter()
            .filter(|definition| {
                let name = crate::custom::name(&definition.key);
                self.columns.columns.iter().any(|column| column.id == name)
            })
            .collect();
        // Every record the on-screen record columns hold is named in one call.
        let names = super::custom::Names::read(
            db,
            scope,
            &on_screen,
            page.entries.iter().map(|person| &person.custom),
        )
        .await?;
        let shown = super::custom::Shown {
            scope,
            display: &display,
            names: &names,
            framed: self.framed,
        };
        let cells = super::custom::cells(db, &shown, &on_screen, &page.entries).await?;
        let mut rows = self.columns.rows.clone();
        for row in &mut rows {
            let Some(person) = page
                .entries
                .iter()
                .find(|p| p.id.get().to_string() == row.key)
            else {
                continue;
            };
            row.dom_id = Some(format!("person-{}", person.id.get()));
            if !add_to.is_empty() {
                row.record = Some((PERSON_KIND.into(), row.key.clone()));
                row.actions = render(bilibi_ui::AddToMenu::new(
                    format!("person-{}-add-to", person.id.get()),
                    person.name.clone(),
                    add_to
                        .iter()
                        .filter(|target| target.has_page())
                        .map(|target| bilibi_ui::AddToItem {
                            label: target.label.into(),
                            href: target.href(&[Reference::new(PERSON_KIND, row.key.clone())]),
                            disabled: None,
                        })
                        .collect(),
                ))?;
            }
            // The tick reads "Select row: <name>" to a screen reader.
            row.label = Some(person.name.clone());
            row.slots.insert("code".into(), Html::text(&person.code));
            row.slots.insert(
                "name".into(),
                render(RecordLink {
                    workspace: self.framed,
                    kind: "core/person",
                    record_id: &person.id.get().to_string(),
                    href: &format!("/contacts/{}", person.id.get()),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(&person.name),
                })?,
            );
            for (key, value) in [("email", &person.email), ("phone", &person.phone)] {
                if !person.restricted.iter().any(|field| field == key) {
                    row.slots
                        .insert(key.into(), Html::text(value.as_deref().unwrap_or("—")));
                }
            }
            for definition in &on_screen {
                let name = crate::custom::name(&definition.key);
                let cell = cells
                    .get(&(person.id.get(), name.clone()))
                    .cloned()
                    .unwrap_or_else(|| Html::text("—"));
                row.slots.insert(name, cell);
            }
        }
        self.page_keys = rows.iter().map(|row| row.key.clone()).collect();
        let mut table = self
            .columns
            .flex_table("persons", rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir);
        // Ticks and the bar only for people who may act on what they tick.
        if may_export || !bulk_fields.is_empty() || !add_to.is_empty() {
            let mut bar = Html::EMPTY;
            // The ticked contacts, to a page that takes them. Not for "all
            // matching": the shortcut names the contacts it carries.
            if !add_to.is_empty()
                && !self.selection.all_matching
                && !self.selection.selected.is_empty()
            {
                let chosen: Vec<Reference> = self
                    .selection
                    .selected
                    .iter()
                    .map(|key| Reference::new(PERSON_KIND, key.clone()))
                    .collect();
                bar.push(&render(bilibi_ui::AddToMenu::new(
                    "persons-add-to-selected",
                    "the selected contacts",
                    add_to
                        .iter()
                        .filter(|target| target.has_page())
                        .map(|target| {
                            let fits = chosen.len() <= target.max;
                            bilibi_ui::AddToItem {
                                label: target.label.into(),
                                href: if fits {
                                    target.href(&chosen)
                                } else {
                                    String::new()
                                },
                                disabled: (!fits).then(|| {
                                    if target.max == 1 {
                                        "Takes one contact at a time.".to_owned()
                                    } else {
                                        format!("Takes at most {} contacts at a time.", target.max)
                                    }
                                }),
                            }
                        })
                        .collect(),
                ))?);
            }
            if may_export {
                bar.push(&render(Button {
                    id: "persons-export-selected",
                    button_type: "button",
                    event: "export_selected",
                    body: Html::text("Export CSV"),
                    ..Button::default()
                })?);
            }
            for field in &bulk_fields {
                bar.push(&render(Button {
                    id: &format!("persons-bulk-{}", field.name.replace('_', "-")),
                    button_type: "button",
                    event: "bulk_open",
                    name: "field",
                    value: &field.name,
                    body: Html::text(&format!("Set {}…", field.label.to_lowercase())),
                    ..Button::default()
                })?);
            }
            self.selection.matching = page.total as u64;
            table.selection = Some(Selection {
                actions: bar,
                ..self.selection.clone()
            });
        }
        table.actions = !add_to.is_empty();
        table.caption = "Contacts";
        table.framed = false;
        if page.entries.is_empty() {
            table.empty = Some(TableEmpty::State(if self.list.has_filters() {
                EmptyState::missing(
                    "No contacts match",
                    "Change the search or the filters, or clear them to see every current contact.",
                )
                .action(render(Button {
                    id: "persons-clear",
                    button_type: "button",
                    event: "clear",
                    body: Html::text("Clear search and filters"),
                    ..Button::default()
                })?)
            } else {
                let empty = EmptyState::missing(
                    "No contacts yet",
                    "Add a contact to keep their details and link them to a company.",
                );
                if can_create {
                    empty.action(render(CreateButton {
                        noun: "Contact",
                        id: "person-new-empty",
                        event: "new",
                        button_type: "button",
                        ..CreateButton::default()
                    })?)
                } else {
                    empty
                }
            }));
        }
        let mut card = render(table)?;
        card.push(&render(Pagination::new(
            "persons-pagination",
            bilibi_ui::PageCounts::new(self.list.page, self.list.page_size, page.total as u64),
            &SIZES,
        ))?);
        body.push(&render(Card {
            id: "persons-card",
            inner_class: "p-0",
            body: card,
            ..Card::default()
        })?);
        if self.draft.is_some() && !self.pages.allowed(db, scope, CREATE).await? {
            self.draft = None;
        }
        if let Some((field, refused)) = &self.bulk {
            if !bulk_fields.iter().any(|offered| offered.name == field.name) {
                self.bulk = None;
            } else {
                let banner = {
                    let client = db.get().await?;
                    bilibi_system::Instance::resolve(&self.pages.settings, &**client)
                        .await?
                        .banner("persons-bulk-instance", "mb-4")
                        .map_err(|_| Error::Internal)?
                };
                body.push(&self.bulk_dialog(
                    field,
                    refused.as_deref(),
                    page.total as u64,
                    banner,
                )?);
            }
        }
        let pages = self.pages.clone();
        if let Some(draft) = &mut self.draft {
            body.push(&render(bilibi_ui::Modal {
                id: "person-create-modal",
                title: "New contact",
                cancel_event: "close_modal",
                body: draft.form(db, &pages, scope).await?,
                ..bilibi_ui::Modal::default()
            })?);
        }
        let html = render(bilibi_ui::Page {
            id: "persons-index",
            body,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        let mut query = self.list.to_params();
        query.extend(self.columns.params());
        if self.draft.is_some() {
            query.insert("new".into(), "1".into());
        }
        Ok(LiveBody {
            html,
            query,
            rows: page.entries.len(),
            ..LiveBody::default()
        })
    }
}
/// The record kind of a contact (`bilibi_records::declare!` in `records.rs`).
const PERSON_KIND: &str = "person";
/// The Contacts list's record type in `base/bulk_data`.
const EXPORT_TYPE: &str = "core/person.contacts";

impl Index {
    /// The list contract's filters for the list as shown.
    fn list_filter(&self) -> Value {
        let mut filter = serde_json::to_value(self.search()).unwrap_or_default();
        if let Some(object) = filter.as_object_mut() {
            object.remove("page");
            object.remove("page_size");
            object.retain(|_, value| !value.is_null() && value.as_str() != Some(""));
        }
        filter
    }

    /// The list as it is shown: its search, filters, sort and page. The
    /// screen reads it, and bulk actions send it less the page, so an export
    /// or update takes exactly the records the list shows.
    fn search(&self) -> Search {
        let list = &self.list;
        Search {
            search: list.search.trim().chars().take(255).collect(),
            kind: match list.filters["kind"].as_str() {
                "human" => Some(PersonKind::Human),
                "agent" => Some(PersonKind::Agent),
                _ => None,
            },
            include_retired: list.filters["retired"] == "all",
            page: list.page as i64,
            page_size: list.page_size as i64,
            // A custom sort the list no longer offers falls back to the name.
            sort: list
                .sort_by
                .clone()
                .filter(|sort| list.spec().sortable.contains_key(sort))
                .unwrap_or_else(|| "name".into()),
            descending: list.sort_dir == Some(SortDir::Desc),
            custom: super::custom::conditions(&list.filters, &self.definitions).0,
        }
    }

    /// Puts what a bulk action takes into its input: the ticked ids, or
    /// the list's filters less the contacts unticked since "Select all".
    /// False when nothing is ticked.
    fn chosen(&self, input: &mut Value) -> bool {
        let selection = &self.selection;
        if selection.all_matching {
            input["filter"] = json!(self.list_filter().to_string());
            if !selection.excluded.is_empty() {
                input["except_ids"] = json!(selection.excluded);
            }
            true
        } else if selection.selected.is_empty() {
            false
        } else {
            input["ids"] = json!(selection.selected);
            true
        }
    }

    /// Starts a CSV export of the list as filtered (or of the ticked
    /// contacts), with the shown non-custom columns, through
    /// `base.bulk_data.export.start`, and opens it.
    async fn export(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
    ) -> Result<LiveBody> {
        let custom_shown = self
            .columns
            .columns
            .iter()
            .any(|column| column.spec.starts_with("cf_"));
        let mut input = json!({
            "record_type": EXPORT_TYPE,
            // The columns on screen: the person's arrangement or the defaults.
            // This page omits custom columns from list exports; custom filters
            // still choose the contacts. Reports offer the custom columns.
            "columns": self
                .columns
                .columns
                .iter()
                .map(|column| column.spec.clone())
                .filter(|spec| !spec.starts_with("cf_"))
                .collect::<Vec<_>>(),
        });
        if event == "export_selected" {
            if !self.chosen(&mut input) {
                return self.view(db, scope).await;
            }
        } else {
            input["filter"] = json!(self.list_filter().to_string());
        }
        let call = self
            .pages
            .call(scope, credential, event, "base.bulk_data.export.start");
        let refused = match self.pages.contracts.submit(db, &call, input).await {
            Ok(result) => {
                if let Some(id) = result["result"]["id"].as_i64() {
                    self.refused = None;
                    return Ok(LiveBody {
                        redirect: Some(format!("/exports/{id}")),
                        flash: Some((
                            bilibi_ui::StatusKind::Success,
                            if custom_shown {
                                "Export started without the custom field columns, which a file cannot hold yet. You get a notice when the file is ready."
                            } else {
                                "Export started. You get a notice when the file is ready."
                            }
                            .into(),
                        )),
                        ..LiveBody::default()
                    });
                }
                "The export could not be started. Try again.".to_owned()
            }
            Err(bilibi_agent_api::Error::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => "You do not have permission to export contacts.".to_owned(),
            // The person's company is a sentence of its own (a switched
            // session, no company), not a fault of the columns or filters.
            Err(bilibi_agent_api::Error::InvalidInput(fields))
                if fields.contains_key("company") =>
            {
                fields["company"].join(" ")
            }
            Err(bilibi_agent_api::Error::InvalidInput(fields)) if fields.contains_key("ids") => {
                format!(
                    "The export could not be started: {}.",
                    fields["ids"].join(", ")
                )
            }
            Err(_) => "The export could not be started with these columns or filters.".to_owned(),
        };
        // A flash shows only with a redirect, so the page keeps the refusal.
        self.refused = Some(refused);
        self.view(db, scope).await
    }

    /// The dialog that sets one field on the ticked contacts.
    fn bulk_dialog(
        &self,
        field: &bilibi_bulk_data::Field,
        refused: Option<&str>,
        matching: u64,
        banner: Html,
    ) -> Result<Html> {
        let count = self.selection.count();
        let mut control = Field::in_form("bulk", "value")
            .id("persons-bulk-value")
            .label(field.label.clone())
            .required()
            .errors(refused.map(|why| vec![why.to_owned()]).unwrap_or_default());
        control = match field.kind {
            _ if !field.choices.is_empty() => control.kind(InputKind::Select).options(
                field
                    .choices
                    .iter()
                    .map(|choice| bilibi_ui::Choice::new(choice.clone(), choice.clone()))
                    .collect(),
            ),
            bilibi_bulk_data::Kind::Boolean => control
                .kind(InputKind::Select)
                .options(bilibi_ui::choices(&[("Yes", "yes"), ("No", "no")])),
            bilibi_bulk_data::Kind::Date => control.kind(InputKind::Date),
            bilibi_bulk_data::Kind::Integer | bilibi_bulk_data::Kind::Number => {
                control.kind(InputKind::Number)
            }
            bilibi_bulk_data::Kind::Text | bilibi_bulk_data::Kind::Custom(_) => control,
        };
        let which = if self.selection.all_matching && !self.selection.excluded.is_empty() {
            format!("{count} of the {matching} contacts the filters match")
        } else if self.selection.all_matching {
            format!("every one of the {count} contacts the filters match")
        } else {
            format!("the {count} ticked contacts")
        };
        // A review opens with which Bilibi it changes (DESIGN.md).
        let mut body = banner;
        body.push(&render(bilibi_ui::Alert {
            kind: bilibi_ui::StatusKind::Info,
            id: "persons-bulk-what",
            class: "",
            body: Html::text(&format!("Sets {} on {which}, each through the same rules as a single edit, in the background. A contact changed since it starts is reported, not overwritten.", field.label.to_lowercase())),
        })?);
        body.push(&render(control)?);
        let mut actions = render(Button {
            id: "persons-bulk-cancel",
            button_type: "button",
            event: "bulk_close",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "persons-bulk-apply",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Starting…",
            body: Html::text(&format!("Change {count} contacts")),
            ..Button::default()
        })?);
        render(bilibi_ui::Modal {
            id: "persons-bulk-modal",
            title: &format!("Set {}", field.label.to_lowercase()),
            cancel_event: "bulk_close",
            body: render(bilibi_ui::Form {
                id: "persons-bulk-form",
                event: "bulk_update",
                change: false,
                class: "",
                body,
                actions,
            })?,
            ..bilibi_ui::Modal::default()
        })
    }

    /// Starts the bulk update through `base.bulk_data.update.start` and
    /// opens it.
    async fn bulk_update(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<LiveBody> {
        let Some((field, _)) = &self.bulk else {
            return self.view(db, scope).await;
        };
        let text =
            bilibi_ui::params::form_values_checked(value, "bulk", bilibi_ui::params::FIELD_LIMIT)
                .map_err(Error::refused)?
                .get("value")
                .cloned()
                .unwrap_or_default();
        let mut input = json!({"record_type": EXPORT_TYPE, "field": field.name, "value": text});
        if !self.chosen(&mut input) {
            self.bulk = None;
            return self.view(db, scope).await;
        }
        let call = self.pages.call(
            scope,
            credential,
            "bulk_update",
            "base.bulk_data.update.start",
        );
        let refused = match self.pages.contracts.submit(db, &call, input).await {
            Ok(result) => match result["result"]["id"].as_i64() {
                Some(id) => {
                    self.bulk = None;
                    self.selection.clear();
                    return Ok(LiveBody {
                        redirect: Some(format!("/updates/{id}")),
                        flash: Some((
                            bilibi_ui::StatusKind::Success,
                            "Bulk update started. You get a notice when it ends.".into(),
                        )),
                        ..LiveBody::default()
                    });
                }
                None => "The update could not be started. Try again.".to_owned(),
            },
            Err(bilibi_agent_api::Error::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => "You do not have permission to change these contacts.".to_owned(),
            Err(bilibi_agent_api::Error::InvalidInput(fields)) => fields
                .values()
                .flatten()
                .cloned()
                .collect::<Vec<_>>()
                .join("; "),
            Err(_) => "The update could not be started. Try again.".to_owned(),
        };
        if let Some((_, why)) = &mut self.bulk {
            *why = Some(refused);
        }
        self.view(db, scope).await
    }
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            // A refused Export stays shown until the person moves the list
            // or acts again; a background refresh keeps it.
            if !matches!(request.input, LiveInput::Refresh) {
                self.refused = None;
            }
            // Ticks name contacts the filters and sort showed; new ones
            // start a new selection.
            let (filter, sort) = (self.list_filter(), self.list.sort_by.clone());
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.list = ListState::parse(query, spec(&self.definitions)?)
                        .map_err(|_| Error::Internal)?;
                    self.columns
                        .from_params(request.db, request.scope, query)
                        .await?;
                    if query.get("new").map(String::as_str) == Some("1")
                        && self.draft.is_none()
                        && self
                            .pages
                            .allowed(request.db, request.scope, CREATE)
                            .await?
                    {
                        self.draft = Some(super::create::Draft::new());
                    }
                }
                LiveInput::Event(value) => match event(value)? {
                    "filters" => {
                        let filters = bilibi_ui::params::form_values_checked(
                            value,
                            bilibi_ui::list_state::FILTERS_FORM,
                            bilibi_ui::params::FIELD_LIMIT,
                        )
                        .map_err(bilibi_database::Error::refused)?;
                        self.list.apply_filters(&filters);
                    }
                    "clear" => {
                        let mut cleared: HashMap<String, String> = self
                            .list
                            .spec()
                            .filters
                            .iter()
                            .map(|(key, filter)| (key.clone(), filter.default_value().to_owned()))
                            .collect();
                        cleared.insert("search".into(), String::new());
                        self.list.apply_filters(&cleared);
                    }
                    "page" => {
                        self.list
                            .put_page(value.get("page").and_then(Value::as_str));
                    }
                    "sort" => {
                        self.list.next_sort(value["sort"].as_str().unwrap_or(""));
                    }
                    "grid" => {
                        let query = self.list.to_params();
                        if let Outcome::Sort(key) = self
                            .columns
                            .handle(
                                request.db,
                                request.scope,
                                &PageColumns::event_values(value)?,
                                bilibi_grid::ViewCaller {
                                    contracts: &self.pages.contracts,
                                    credential: request.credential,
                                    service: super::SERVICE,
                                    event: "grid",
                                    query,
                                },
                            )
                            .await?
                        {
                            self.list.next_sort(&key);
                        }
                    }
                    "new" => {
                        if self
                            .pages
                            .allowed(request.db, request.scope, CREATE)
                            .await?
                        {
                            self.draft = Some(super::create::Draft::new());
                        }
                    }
                    "export" | "export_selected" => {
                        let event = event(value)?;
                        return self
                            .export(request.db, request.scope, request.credential, event)
                            .await;
                    }
                    "select" => self.selection.apply(
                        value["op"].as_str().unwrap_or(""),
                        value["key"].as_str(),
                        &self.page_keys,
                    ),
                    "bulk_open" => {
                        let fields = {
                            let client = request.db.get().await?;
                            self.pages
                                .bulk
                                .offers(&**client, request.scope, EXPORT_TYPE, &self.masked)
                                .await?
                                .fields
                        };
                        let wanted = value["field"].as_str().unwrap_or("");
                        self.bulk = fields
                            .into_iter()
                            .find(|field| field.name == wanted)
                            .map(|field| (field, None));
                    }
                    "bulk_close" => self.bulk = None,
                    "bulk_update" => {
                        return self
                            .bulk_update(request.db, request.scope, request.credential, value)
                            .await;
                    }
                    "close_modal" => self.draft = None,
                    "validate" | "create" => {
                        let pages = self.pages.clone();
                        let Some(draft) = &mut self.draft else {
                            return self.view(request.db, request.scope).await;
                        };
                        if let Some(id) = draft
                            .submit(
                                request.db,
                                &pages,
                                request.scope,
                                request.credential,
                                event(value)? == "create",
                                value,
                            )
                            .await?
                        {
                            self.draft = None;
                            return Ok(LiveBody {
                                redirect: Some(format!("/contacts/{}", id.get())),
                                flash: Some((
                                    bilibi_ui::StatusKind::Success,
                                    "Contact created.".into(),
                                )),
                                ..LiveBody::default()
                            });
                        }
                    }
                    "clear-flash" => {}
                    // A record field's picker in the new-contact dialog.
                    other @ (super::custom::PICK_EVENT | super::custom::CLEAR_EVENT) => {
                        if let Some(draft) = &mut self.draft {
                            draft.pick(request.db, request.scope, other, value).await?;
                        }
                    }
                    _ => return Err(Error::Invalid),
                },
            }
            if self.list_filter() != filter || self.list.sort_by != sort {
                self.selection.clear();
            }
            self.view(request.db, request.scope).await
        })
    }
}

fn agent_filter_details<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
) -> bilibi_grid::PageDetailsFuture<'a> {
    Box::pin(async move {
        let definitions = crate::custom::fields()?
            .active(client, scope, crate::custom::RECORD_TYPE)
            .await?;
        Ok(definitions.iter().take(super::custom::LIST_MAX).flat_map(|field| {
            super::custom::filter_keys(field).into_iter().map(move |(key, operator)| json!({"key":key,"type":"string","label":field.label,"operator":operator}))
        }).collect())
    })
}

fn agent_columns<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        let masked = withheld(client, scope).await?;
        let definitions = crate::custom::fields()?
            .active(client, scope, crate::custom::RECORD_TYPE)
            .await?;
        columns(
            views,
            &masked,
            &definitions[..definitions.len().min(super::custom::LIST_MAX)],
        )
    })
}

bilibi_grid::contribute_page_metadata!(
    "core/person",
    "core/person.grid-page",
    "persons",
    None,
    crate::contributions::LIST,
    Some(|| SPEC.clone()),
    &[],
    Some(agent_filter_details),
    agent_columns
);
