use super::fields;
use crate::{Company, Params};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::{PageColumns, PageViews};
use bilibi_tenancy::Scope;
use bilibi_ui::*;
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};
use tokio_postgres::GenericClient;

bilibi_table_columns::table_columns! { "core/company",
    static COMPANIES = bilibi_table_columns::TableColumns::new("companies")
        .shown(&[("parent_id", "parent_name")]);
}

pub(crate) fn render(value: &impl Template) -> Result<Html> {
    Html::render(value).map_err(|_| Error::Internal)
}
pub(crate) async fn allowed(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    key: &str,
) -> Result<bool> {
    match bilibi_authz::authorize_key(client, scope, key).await {
        Ok(()) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(e) => Err(e),
    }
}
pub(super) fn columns(
    views: Arc<PageViews>,
    masked: &HashSet<String>,
    custom: &[bilibi_custom_fields::Definition],
) -> Result<PageColumns> {
    let mut columns: Vec<BuiltinColumn> = [
        ("name", "Name", true),
        ("code", "Code", false),
        ("parent_name", "Parent", false),
        ("status", "Status", true),
        ("relationship", "Relationship", false),
        ("jurisdiction", "Jurisdiction", true),
    ]
    .into_iter()
    .filter(|(id, _, _)| !masked.contains(*id))
    .map(|(id, label, sort)| {
        let column = BuiltinColumn::new(id, label);
        if sort {
            column.sortable(id)
        } else {
            column
        }
    })
    .collect();
    // The page's own columns are the defaults; a tenant's custom fields are
    // there to add in the table tab, and sort by their own key (not
    // several choices or a record, which have no order to sort by).
    let defaults: Vec<String> = columns.iter().map(|column| column.id.clone()).collect();
    for field in custom.iter().take(crate::list_fields::MAX_CUSTOM_COLUMNS) {
        let id = crate::list_fields::custom_id(&field.key);
        let column = BuiltinColumn::new(&id, &field.label);
        columns.push(if crate::list_fields::custom_sortable(field.kind) {
            column.sortable(&id)
        } else {
            column
        });
    }
    let record_fields = record_slots(masked)?;
    let scalar_sorts = crate::field_contributions::definitions()?
        .into_iter()
        .map(|(_, field)| (field.grid_column.into(), field.id.into()))
        .collect();
    let defaults: Vec<&str> = defaults.iter().map(String::as_str).collect();
    // columns: COMPANIES
    PageColumns::mount(views, "companies", columns)
        .map(|columns| columns.with_defaults(&defaults))
        .and_then(|columns| columns.with_record_slots(&record_fields))
        .map(|columns| columns.with_scalar_sorts(scalar_sorts))
        .map(|columns| columns.with_database(&COMPANIES))
        .map_err(|_| Error::Internal)
}

/// Facts the Company page actually fills into its own row slots. Keep other
/// Company Grid fields as projections.
pub(super) fn record_slots(masked: &HashSet<String>) -> Result<Vec<bilibi_ui::RecordField>> {
    let filled_slots = ["name", "code", "parent_name", "status", "jurisdiction"];
    let mut record_fields = fields::ALL
        .iter()
        .filter(|field| {
            field
                .slot_id()
                .is_some_and(|slot| filled_slots.contains(&slot.as_str()))
        })
        .copied()
        .collect::<Vec<_>>();
    let installed = bilibi_grid::installed().map_err(|_| Error::Internal)?;
    if let Some(table) = installed.table("companies") {
        let contributed_ids = crate::field_contributions::definitions()
            .map_err(|_| Error::Internal)?
            .into_iter()
            .map(|(_, field)| field.id)
            .collect::<HashSet<_>>();
        let additions = table
            .record_fields()
            .iter()
            .filter(|field| contributed_ids.contains(field.id))
            .filter(|field| !record_fields.iter().any(|existing| existing.id == field.id))
            .filter(|field| !masked.contains(field.id))
            .copied()
            .collect::<Vec<_>>();
        record_fields.extend(additions);
    }
    Ok(record_fields)
}
/// Own company, then each relationship role the own companies give it.
fn relationship_cell(standing: &crate::Standing) -> Result<Html> {
    let mut badges: Vec<(BadgeKind, &str)> = Vec::new();
    if standing.own {
        badges.push((BadgeKind::Neutral, "Own company"));
    }
    badges.extend(
        standing
            .roles
            .iter()
            .map(|role| (BadgeKind::Neutral, role.name.as_str())),
    );
    if badges.is_empty() {
        return render(&ReadValue {
            value: None,
            empty: "—",
        });
    }
    Ok(status_badges(&badges))
}
pub(super) fn badge(status: &str) -> Result<Html> {
    render(&Badge::status(
        match status {
            "active" => BadgeKind::Success,
            "pending" => BadgeKind::Warning,
            "suspended" => BadgeKind::Danger,
            _ => BadgeKind::Neutral,
        },
        status,
    ))
}
pub(super) fn page(id: &str, variant: PageVariant, body: Html) -> Result<String> {
    Page {
        id,
        variant,
        body,
        ..Page::default()
    }
    .render()
    .map_err(|_| Error::Internal)
}
pub(super) fn card(id: &str, body: Html, flat: bool) -> Result<Html> {
    render(&Card {
        id,
        inner_class: if flat { "p-0" } else { "" },
        body,
        ..Card::default()
    })
}
fn link(id: &str, title: &str, href: &str) -> Result<Html> {
    render(&ActionLink {
        id,
        icon: "manage",
        title,
        href,
        body: Html::text(title),
        ..ActionLink::default()
    })
}
pub(super) fn back(id: &str) -> Result<Html> {
    render(&BackLink {
        id,
        href: "/companies",
        title: "Back to companies",
        ..BackLink::default()
    })
}

#[derive(Template)]
#[template(path = "list.html")]
struct ListBody {
    header: Html,
    toolbar: Html,
    card: Html,
}
#[derive(Template)]
#[template(path = "company_name.html")]
struct CompanyName<'a> {
    link: Html,
    legal: Option<&'a str>,
}
pub(super) async fn list(
    db: &mut bilibi_database::Db,
    scope: &Scope,
    data: &crate::Page,
    params: &Params,
    columns: &PageColumns,
    workspace: bool,
    extension_fields: ExtensionListFields<'_>,
    add_to: &[bilibi_records::AddTo],
) -> Result<String> {
    let custom_columns: Vec<&crate::list_fields::AvailableField> = extension_fields
        .available
        .iter()
        .filter(|field| field.custom.is_some())
        .filter(|field| columns.columns.iter().any(|column| column.id == field.id))
        .collect();
    let named = custom_references(
        db,
        scope,
        &custom_columns
            .iter()
            .filter_map(|field| field.custom.as_ref())
            .collect::<Vec<_>>(),
        &extension_fields.custom_values.values().collect::<Vec<_>>(),
    )
    .await?;
    let connection = db.get().await?;
    let client = &**connection;
    let mut actions = Html::EMPTY;
    if bilibi_authz::holds(client, scope, crate::CREATE).await? {
        actions.push(&render(&CreateButton {
            noun: "Company",
            href: "/companies/create",
            id: "companies-add",
            class: "",
            event: "",
            button_type: "button",
        })?);
    }
    actions.push(&link(
        "companies-department-types",
        "Department types",
        "/companies/department-types",
    )?);
    actions.push(&link(
        "companies-legal-entity-types",
        "Legal entity types",
        "/companies/legal-entity-types",
    )?);
    actions.push(&link(
        "companies-relationship-types",
        "Relationship roles",
        "/companies/relationship-types",
    )?);
    let header = render(&Header {
        title_actions: Html::EMPTY,
        title: Html::text("Companies"),
        subtitle: "",
        actions,
    })?;
    let placeholder = if extension_fields.masked.contains("email")
        && extension_fields.masked.contains("jurisdiction")
    {
        "Search by name, code, or legal name…"
    } else if extension_fields.masked.contains("email") {
        "Search by name, code, legal name, or jurisdiction…"
    } else if extension_fields.masked.contains("jurisdiction") {
        "Search by name, code, legal name, or email…"
    } else {
        "Search by name, code, legal name, email, or jurisdiction…"
    };
    let own_value = match params.own {
        Some(true) => "own",
        Some(false) => "other",
        None => "",
    };
    let mut controls = vec![
        ToolbarControl::search(
            "companies-search",
            "search",
            "Search companies",
            &params.q,
            placeholder,
        ),
        ToolbarControl::select(
            "companies-status-filter",
            "status_filter",
            "Status filter",
            &params.status,
            choices(&[
                ("All statuses", ""),
                ("Active", "active"),
                ("Suspended", "suspended"),
                ("Pending", "pending"),
                ("Archived", "archived"),
            ]),
        )
        .grid_field("companies.status"),
    ];
    if extension_fields.offers_own {
        controls.push(ToolbarControl::select(
            "companies-own-filter",
            "own_filter",
            "Company filter",
            own_value,
            choices(&[
                ("All companies", ""),
                ("Own companies", "own"),
                ("Other companies", "other"),
            ]),
        ));
    }
    if !extension_fields.roles.is_empty() {
        let mut roles = vec![("All relationships".to_owned(), String::new())];
        roles.extend(
            extension_fields
                .roles
                .iter()
                .map(|role| (role.name.clone(), role.code.clone())),
        );
        controls.push(ToolbarControl::select(
            "companies-relationship-filter",
            "relationship_filter",
            "Relationship filter",
            &params.relationship,
            choices(&roles),
        ));
    }
    let filters = FilterToolbar::new("companies-filters", controls);
    let mut words = filters.words();
    words.extend(extension_fields.filters.iter().filter_map(|filter| {
        let mut fields = extension_fields.available.iter();
        let field = fields.find(|field| field.id == filter.field)?;
        Some(
            format!("{} {}", field.label, filter.value)
                .trim()
                .to_owned(),
        )
    }));
    let mut toolbar = render(&filters)?;
    toolbar.push(&field_filter_controls(&extension_fields, data)?);
    let ids: Vec<i64> = data.rows.iter().map(|row| row.id).collect();
    let choice_labels = extension_choice_labels(client, scope, &extension_fields).await?;
    let facts=client.query("SELECT c.id,p.name,(t.company_id IS NOT NULL) FROM companies c LEFT JOIN companies p ON p.id=c.parent_id AND p.tenant_id=c.tenant_id AND p.deleted_at IS NULL LEFT JOIN tenant_primary_companies t ON t.tenant_id=c.tenant_id AND t.company_id=c.id WHERE c.tenant_id=$1 AND c.id=ANY($2)",&[&scope.tenant(),&ids]).await?;
    let mut rows = columns.rows.clone();
    for row in &mut rows {
        let company = data
            .rows
            .iter()
            .find(|c| c.id.to_string() == row.key)
            .ok_or(Error::Internal)?;
        let href = format!("/companies/{}", company.id);
        let id = company.id.to_string();
        let name = render(&RecordLink {
            workspace,
            kind: "core/company",
            record_id: &id,
            href: &href,
            class: "font-medium text-ink-strong hover:underline",
            body: Html::text(&company.name),
        })?;
        let name = render(&CompanyName {
            link: name,
            legal: if columns.mode() == RowMode::Normal {
                company
                    .legal_name
                    .as_deref()
                    .filter(|name| *name != company.name)
            } else {
                None
            },
        })?;
        row.slots.insert("name".into(), name);
        row.slots.insert(
            "code".into(),
            render(&Code {
                text: &company.code,
            })?,
        );
        row.slots.insert("status".into(), badge(&company.status)?);
        if let Some(standing) = data
            .standing
            .as_ref()
            .and_then(|standing| standing.get(&company.id))
        {
            row.slots
                .insert("relationship".into(), relationship_cell(standing)?);
        }
        row.slots.insert(
            "jurisdiction".into(),
            render(&ReadValue {
                value: company.jurisdiction.as_deref(),
                empty: "—",
            })?,
        );
        if let Some(fact) = facts.iter().find(|r| r.get::<_, i64>(0) == company.id) {
            row.slots.insert(
                "parent_name".into(),
                render(&ReadValue {
                    value: fact.get::<_, Option<String>>(1).as_deref(),
                    empty: "None",
                })?,
            );
            if fact.get::<_, bool>(2) {
                row.actions = render(&Badge {
                    kind: BadgeKind::Neutral,
                    dot: false,
                    class: "",
                    body: Html::text("Primary"),
                })?;
            }
        }
        if !add_to.is_empty() {
            row.record = Some(("company".into(), id.clone()));
            row.actions.push(&render(&AddToMenu::new(
                format!("company-{id}-add-to"),
                company.name.clone(),
                add_to
                    .iter()
                    .filter(|target| target.has_page())
                    .map(|target| AddToItem {
                        label: target.label.into(),
                        href: target.href(&[bilibi_records::Reference::new("company", id.clone())]),
                        disabled: None,
                    })
                    .collect(),
            ))?);
        }
        if let Some(fields) = extension_fields.values.get(&company.id) {
            for (_, definition) in
                crate::field_contributions::definitions().map_err(|_| Error::Internal)?
            {
                let slot = fields::ALL
                    .iter()
                    .chain(
                        bilibi_grid::installed()
                            .map_err(|_| Error::Internal)?
                            .table("companies")
                            .ok_or(Error::Internal)?
                            .record_fields()
                            .iter(),
                    )
                    .find(|field| field.id == definition.id)
                    .and_then(|field| field.slot_id())
                    .ok_or(Error::Internal)?;
                if columns.columns.iter().any(|column| column.id == slot) {
                    let value = fields.get(definition.id).and_then(Value::as_str);
                    let display_value = match (definition.kind, value) {
                        (crate::CompanyFieldKind::Date, Some(value)) => value
                            .parse::<jiff::civil::Date>()
                            .ok()
                            .map(|date| extension_fields.display.render_date(date))
                            .unwrap_or_else(|| value.to_owned()),
                        (_, Some(value)) => value.to_owned(),
                        (_, None) => String::new(),
                    };
                    row.slots.insert(
                        slot.clone(),
                        if extension_fields.masked.contains(definition.id) {
                            render(&Restricted::new(format!(
                                "company-{}-restricted",
                                definition.id
                            )))?
                        } else {
                            render(&ReadValue {
                                value: (!display_value.is_empty())
                                    .then_some(display_value.as_str()),
                                empty: "—",
                            })?
                        },
                    );
                    if !extension_fields.masked.contains(definition.id)
                        && matches!(definition.kind, crate::CompanyFieldKind::Choice { .. })
                    {
                        if let Some(code) = value {
                            if let Some(label) = choice_labels
                                .get(definition.id)
                                .and_then(|labels| labels.get(code))
                            {
                                row.slots.insert(slot, Html::text(label));
                            }
                        }
                    }
                }
            }
        }
    }
    let custom_fields = crate::field_contributions::custom_fields()?;
    for field in &custom_columns {
        let definition = field.custom.as_ref().ok_or(Error::Internal)?;
        let multiple = if field.kind == crate::list_fields::ListKind::Choices {
            let values = extension_fields
                .custom_values
                .values()
                .filter_map(|row| row.get(&definition.key));
            Some(
                custom_fields
                    .choice_labels(client, scope, definition, values)
                    .await?,
            )
        } else {
            None
        };
        for row in &mut rows {
            let id: i64 = row.key.parse().map_err(|_| Error::Internal)?;
            let held = extension_fields
                .custom_values
                .get(&id)
                .and_then(|values| values.get(&definition.key));
            let value = held.and_then(Value::as_str);
            if field.kind == crate::list_fields::ListKind::Reference {
                let pill = reference_pill(
                    &named,
                    definition,
                    value,
                    &format!("company-{id}-{}", field.id.replace('_', "-")),
                    workspace,
                )?;
                row.slots.insert(
                    field.id.clone(),
                    match pill {
                        Some(pill) => render(&pill)?,
                        None => render(&ReadValue {
                            value: None,
                            empty: "—",
                        })?,
                    },
                );
                continue;
            }
            let shown = match (&field.kind, value) {
                (crate::list_fields::ListKind::Choices, _) => {
                    multiple.as_ref().ok_or(Error::Internal)?.text(held)
                }
                (crate::list_fields::ListKind::Boolean, Some(value)) => match value {
                    "true" => "Yes".into(),
                    "false" => "No".into(),
                    _ => value.to_owned(),
                },
                (crate::list_fields::ListKind::Date, Some(value)) => value
                    .parse::<jiff::civil::Date>()
                    .ok()
                    .map(|date| extension_fields.display.render_date(date))
                    .unwrap_or_else(|| value.to_owned()),
                (crate::list_fields::ListKind::Choice { .. }, Some(code)) => choice_labels
                    .get(&field.id)
                    .and_then(|labels| labels.get(code))
                    .cloned()
                    .unwrap_or_else(|| code.to_owned()),
                (_, Some(value)) => value.to_owned(),
                (_, None) => String::new(),
            };
            row.slots.insert(
                field.id.clone(),
                render(&ReadValue {
                    value: (!shown.is_empty()).then_some(shown.as_str()),
                    empty: "—",
                })?,
            );
        }
    }
    let counts = PageCounts::new(params.page as u64, params.size as u64, data.total as u64);
    let mut table = columns
        .flex_table("companies", rows)
        .sorted(
            Some(&params.sort),
            Some(if params.dir == "desc" {
                SortDir::Desc
            } else {
                SortDir::Asc
            }),
        )
        .filtered(words)
        .pagination(Pagination::new(
            "companies-pagination",
            counts,
            &[25, 50, 100, 300],
        ));
    table.phone_columns = vec!["name", "status", "relationship", "code"];
    table.caption = "Companies";
    table.framed = false;
    table.actions = true;
    let filtered = !params.q.is_empty()
        || !params.status.is_empty()
        || params.own.is_some()
        || !params.relationship.is_empty()
        || !params.field_filters.is_empty();
    let title = if data.limited {
        "Company list limited".into()
    } else if filtered {
        let mut title = String::from("No ");
        if !params.status.is_empty() {
            title.push_str(&params.status);
            title.push(' ');
        }
        match params.own {
            Some(true) => title.push_str("own "),
            Some(false) => title.push_str("other "),
            None => {}
        }
        title.push_str("companies");
        if !params.relationship.is_empty() {
            let role = extension_fields
                .roles
                .iter()
                .find(|role| role.code == params.relationship)
                .map_or(params.relationship.as_str(), |role| role.name.as_str());
            title.push_str(" with relationship ");
            title.push_str(role);
        }
        if !params.q.is_empty() {
            title.push_str(&format!(" match “{}”", params.q));
        }
        title
    } else {
        "No companies yet".into()
    };
    let recovery = if filtered {
        render(&Button {
            id: "companies-clear",
            event: "clear_filters",
            body: Html::text("Clear search and filter"),
            ..Button::default()
        })?
    } else {
        Html::EMPTY
    };
    table.empty = Some(TableEmpty::State(
        EmptyState::missing(
            &title,
            if data.limited {
                &data.notice
            } else if filtered {
                "Clear the search and filter to see every company."
            } else {
                "Create your first company."
            },
        )
        .action(recovery),
    ));
    let contents = render(&table)?;
    page(
        "companies-index",
        PageVariant::List,
        render(&ListBody {
            header,
            toolbar,
            card: card("companies-card", contents, true)?,
        })?,
    )
}

/// Names every record the tenant's record fields `definitions` hold among
/// `values`, in one call with the reader's own access, keyed by the
/// reference as stored. A record the reader cannot see comes back unnamed.
pub(super) async fn custom_references(
    db: &mut Db,
    scope: &Scope,
    definitions: &[&bilibi_custom_fields::Definition],
    values: &[&serde_json::Map<String, Value>],
) -> Result<HashMap<bilibi_records::Reference, bilibi_records::Resolved>> {
    let mut references: BTreeSet<bilibi_records::Reference> = BTreeSet::new();
    for definition in definitions
        .iter()
        .filter(|definition| definition.kind == bilibi_custom_fields::Kind::Reference)
    {
        let target = definition.target.as_deref().ok_or(Error::Internal)?;
        references.extend(
            values
                .iter()
                .filter_map(|values| values.get(&definition.key)?.as_str())
                .filter(|id| !id.is_empty())
                .map(|id| bilibi_records::Reference::new(target, id)),
        );
    }
    if references.is_empty() {
        return Ok(HashMap::new());
    }
    let references: Vec<_> = references.into_iter().collect();
    Ok(crate::field_contributions::custom_fields()?
        .records()
        .resolve(db, scope, &references)
        .await?
        .into_iter()
        .map(|resolved| (resolved.reference.clone(), resolved))
        .collect())
}

/// A record field's value as the shared pill (unavailable when the reader
/// cannot see it, never its raw id); `None` when it holds none.
pub(super) fn reference_pill(
    named: &HashMap<bilibi_records::Reference, bilibi_records::Resolved>,
    definition: &bilibi_custom_fields::Definition,
    id: Option<&str>,
    dom_id: &str,
    workspace: bool,
) -> Result<Option<RelatedRecord>> {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let target = definition.target.as_deref().ok_or(Error::Internal)?;
    let resolved = named
        .get(&bilibi_records::Reference::new(target, id))
        .ok_or(Error::Internal)?;
    Ok(Some(resolved.pill(format!("{dom_id}-pill"), workspace)))
}

pub(super) struct ExtensionListFields<'a> {
    pub masked: &'a HashSet<String>,
    pub values: &'a std::collections::BTreeMap<i64, crate::CompanyFieldValues>,
    /// The tenant's custom values of the companies on the page.
    pub custom_values: &'a std::collections::BTreeMap<i64, serde_json::Map<String, Value>>,
    pub display: &'a bilibi_datetime::DisplayContext,
    pub picklists: &'a bilibi_picklists::PickLists,
    pub filters: &'a [crate::FieldFilter],
    pub available: &'a [crate::list_fields::AvailableField],
    pub filter_notice: &'a str,
    /// The relationship roles the list may filter by; none when the reader may not read them.
    pub roles: &'a [crate::StandingRole],
    /// Whether the reader may filter by and see which companies are the tenant's own.
    pub offers_own: bool,
}

async fn extension_choice_labels(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    fields: &ExtensionListFields<'_>,
) -> Result<HashMap<String, HashMap<String, String>>> {
    let mut labels: HashMap<String, HashMap<String, String>> = HashMap::new();
    for available in fields.available {
        let crate::list_fields::ListKind::Choice { picklist } = &available.kind else {
            continue;
        };
        let codes = match available.custom_key() {
            Some(key) => fields
                .custom_values
                .values()
                .filter_map(|values| values.get(key))
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<BTreeSet<_>>(),
            None => fields
                .values
                .values()
                .filter_map(|values| values.get(available.id.as_str()))
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<BTreeSet<_>>(),
        };
        for code in codes {
            if let Some(choice) = available.choices.iter().find(|choice| choice.value == code) {
                labels
                    .entry(available.id.clone())
                    .or_default()
                    .insert(code, choice.label.clone());
            } else if let Some(label) = fields
                .picklists
                .label(client, scope, picklist, &code)
                .await?
            {
                let text = if label.retired {
                    format!("{} (retired)", label.text)
                } else {
                    label.text
                };
                labels
                    .entry(available.id.clone())
                    .or_default()
                    .insert(code, text);
            }
        }
    }
    Ok(labels)
}

#[derive(Template)]
#[template(
    source = "<code class=\"text-xs font-medium tabular-nums\">{{ text }}</code>",
    ext = "html"
)]
struct Code<'a> {
    text: &'a str,
}

pub(super) struct Options {
    pub types: Vec<Choice>,
    pub countries: Vec<Choice>,
}
pub(super) async fn options(client: &(impl GenericClient + Sync), create: bool) -> Result<Options> {
    let types = crate::reference_types::list_legal_entity_types(
        client,
        crate::reference_types::TypeSort::Name,
        crate::reference_types::Direction::Asc,
    )
    .await?
    .into_iter()
    .filter(|t| !create || t.is_active)
    .map(|t| Choice::new(t.name, t.id.to_string()).detail(t.code))
    .collect();
    let countries = client
        .query(
            "SELECT iso,country FROM geonames_countries ORDER BY country",
            &[],
        )
        .await?
        .into_iter()
        .map(|r| Choice::new(r.get::<_, &str>(1), r.get::<_, &str>(0)).detail(r.get::<_, &str>(0)))
        .collect();
    Ok(Options { types, countries })
}
/// The parent picker: a search over the tenant's companies (Base Records,
/// under the reader's own permissions) instead of a list of every company.
/// The owner still checks the chosen parent on save.
pub(super) struct ParentPicker<'a> {
    pub query: &'a str,
    pub hits: Vec<PickerHit>,
    /// The create form's chosen parent: its id and name.
    pub chosen: Option<(i64, &'a str)>,
    /// The record page's Change was pressed: search instead of the pill.
    pub changing: bool,
}
pub(super) const PARENT_FORM: &str = "parent";
/// The record pickers of the tenant's record fields, each keyed by its
/// `cf_<key>` name: the typed search and its hits, and the create form's
/// chosen record (the record page saves a pick at once).
#[derive(Default)]
pub(super) struct CustomPickers {
    pub queries: HashMap<String, String>,
    pub hits: HashMap<String, Vec<PickerHit>>,
    pub chosen: HashMap<String, bilibi_records::Resolved>,
}
/// The form namespace a record field's search posts in
/// (`custom_reference[cf_<key>]` for the held choice).
pub(super) const CUSTOM_REFERENCE_FORM: &str = "custom_reference";
/// The record page's search event of a record field's picker.
pub(super) const CUSTOM_REFERENCE_SEARCH: &str = "custom_reference_search";
/// Every record field's pick and clear events, with the field's name
/// (`cf_<key>`) as `key`: fixed names, so the page declares them with their
/// contract.
pub(super) const CUSTOM_PICK: &str = "pick_custom_reference";
pub(super) const CUSTOM_CLEAR: &str = "clear_custom_reference";
/// The picker of the record field `definition` (named `name`), with the
/// record it holds or was chosen, if any, and its refusal beneath.
/// `saves` is true on the record page, where clearing saves at once.
pub(super) fn custom_picker(
    pickers: &CustomPickers,
    definition: &bilibi_custom_fields::Definition,
    name: &str,
    selected: Option<(String, RelatedRecord)>,
    errors: Vec<String>,
    saves: bool,
) -> Result<Html> {
    let picker = RecordPicker::new(
        &format!("company-{}", name.replace('_', "-")),
        CUSTOM_REFERENCE_FORM,
        name,
        &definition.label,
        pickers
            .queries
            .get(name)
            .map(String::as_str)
            .unwrap_or_default(),
        pickers
            .hits
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or_default(),
        selected
            .as_ref()
            .map(|(value, pill)| (value.as_str(), pill.clone())),
        (CUSTOM_PICK, CUSTOM_CLEAR),
        errors,
    )
    .key(name)
    .search_name(format!("custom_reference_search[{name}]"));
    render(&if saves { picker.in_fact() } else { picker })
}
pub(super) fn parent_pill(id: i64, label: &str, link: bool, workspace: bool) -> RelatedRecord {
    RelatedRecord::new(
        "company-parent-pill",
        "core/company",
        id.to_string(),
        RecordState::Named {
            label: label.to_owned(),
            href: link.then(|| format!("/companies/{id}")),
        },
    )
    .workspace(workspace)
}
/// `label` names the search box: the record page's fact already says
/// "Parent company", the create form's field does not.
pub(super) fn parent_picker(
    picker: &ParentPicker<'_>,
    label: &str,
    selected: Option<(i64, RelatedRecord)>,
    events: (&str, &str),
    errors: Vec<String>,
) -> Result<Html> {
    let value = selected
        .as_ref()
        .map(|(id, pill)| (format!("company:{id}"), pill.clone()));
    render(&RecordPicker::new(
        "company-parent",
        PARENT_FORM,
        "parent",
        label,
        picker.query,
        &picker.hits,
        value
            .as_ref()
            .map(|(value, pill)| (value.as_str(), pill.clone())),
        events,
        errors,
    ))
}
pub(super) fn choice(
    words: &bilibi_grid::RecordWords,
    id: &str,
    name: &str,
    value: String,
    options: Vec<Choice>,
    status: CommitStatus,
    company: &Company,
    editable: bool,
) -> Result<Html> {
    let display = options
        .iter()
        .find(|c| c.value == value)
        .map(|c| c.label.as_str())
        .unwrap_or("—");
    let label = words.get(&fields::get(name));
    let editor = render(
        &Combobox::new(format!("{id}-input"), name)
            .value(&value)
            .options(options.clone())
            .placeholder("None")
            .aria_label(label)
            .wrapper_class("mb-0"),
    )?;
    let display = if value.is_empty() {
        render(&MutedValue { text: display })?
    } else {
        Html::text(display)
    };
    let mut field = InlineField::new(id, name, format!("Edit {label}"), value)
        .version(company.version)
        .status(status)
        .allow_empty();
    if name == "legal_entity_type_id" {
        field.save_event = "save_legal_entity_type".into();
    }
    field.id_value = company.id.to_string();
    field.editable = editable;
    render(&InlineChoice {
        field,
        display,
        editor,
    })
}
/// The company's time zone: what is in force now, and the shared time zone
/// field that searches the zones as the person types instead of carrying all
/// of them.
pub(super) struct ZonePicker<'a> {
    pub zone: &'a crate::time_zone::TimeZone,
    pub query: &'a str,
    pub hits: &'a [PickerHit],
    /// Change was pressed: search instead of the read value.
    pub changing: bool,
}
pub(super) const ZONE_FORM: &str = "time_zone";
pub(super) fn time_zone_fact(
    picker: &ZonePicker<'_>,
    editable: bool,
    status: CommitStatus,
) -> Result<Html> {
    let text = picker.zone.text();
    render(
        &TimeZoneField::new(
            "company-time-zone",
            ZONE_FORM,
            "zone",
            "Time zone",
            picker.query,
            picker.hits.to_vec(),
        )
        .chosen(&picker.zone.effective, "")
        .fact(TimeZoneFact {
            display: &text,
            editable,
            editing: picker.changing,
            open_event: "change_time_zone",
            search_event: "time_zone_search",
            pick_event: "pick_time_zone",
            cancel_event: "keep_time_zone",
            clear_event: if picker.zone.own.is_empty() {
                ""
            } else {
                "clear_time_zone"
            },
            clear_label: "Use default time zone",
            status,
        }),
    )
}

#[derive(Template)]
#[template(source = "<div class=\"{{ class }}\">{{ body }}</div>", ext = "html")]
pub(super) struct Actions<'a> {
    pub class: &'a str,
    pub body: Html,
}
#[derive(Template)]
#[template(
    source = "<span{% if value.is_none() %} class=\"text-ink-faint\"{% endif %}>{{ value.unwrap_or(empty) }}</span>",
    ext = "html"
)]
struct ReadValue<'a> {
    value: Option<&'a str>,
    empty: &'a str,
}

#[derive(Template)]
#[template(
    source = "<span class=\"text-ink-muted\">{{ text }}</span>",
    ext = "html"
)]
pub(super) struct MutedValue<'a> {
    pub text: &'a str,
}

// Children columns are independent of Departments.
pub(super) fn children_builtins() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("name", "Name").grid_field("companies.name"),
        BuiltinColumn::new("status", "Status").grid_field("companies.status"),
        BuiltinColumn::new("legal_entity_type", "Legal entity type")
            .grid_field("legal_entity_types.name"),
        BuiltinColumn::new("jurisdiction", "Jurisdiction").grid_field("companies.jurisdiction"),
    ]
}
/// The detail page's Departments table:
/// built-in columns only, with Manage leading to the departments page.
pub(super) fn department_builtins() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("type", "Department type").grid_field("departments.type_name"),
        BuiltinColumn::new("category", "Category"),
        BuiltinColumn::new("head", "Head"),
        BuiltinColumn::new("status", "Status").grid_field("departments.status"),
    ]
}

// List filters use shared forms; each condition stays
// together at narrow widths instead of being reordered as a search control.
fn field_filter_controls(state: &ExtensionListFields<'_>, page: &crate::Page) -> Result<Html> {
    let mut result = Html::EMPTY;
    for (index, message) in [state.filter_notice, page.notice.as_str()]
        .into_iter()
        .enumerate()
    {
        if !message.is_empty() {
            result.push(&render(&Alert {
                id: &format!("company-field-filter-notice-{index}"),
                kind: StatusKind::Warning,
                body: Html::text(message),
                ..Alert::default()
            })?);
        }
    }
    for (index, filter) in state.filters.iter().enumerate() {
        let prefix = format!("company-field-filter-{index}");
        let selected = state
            .available
            .iter()
            .find(|field| field.id == filter.field && field.kind.filterable());
        let mut choices = vec![Choice::new("Choose a field", "")];
        choices.extend(
            state
                .available
                .iter()
                .filter(|field| field.kind.filterable())
                .map(|field| Choice::new(&field.label, &field.id)),
        );
        if selected.is_none() && !filter.field.is_empty() {
            choices.push(Choice::new("Unavailable field", &filter.field));
        }
        let mut body = render(
            &Field::in_form("condition", "index")
                .id(format!("{prefix}-index"))
                .kind(InputKind::Hidden)
                .value(index.to_string()),
        )?;
        body.push(&render(
            &Field::in_form("condition", "field")
                .id(format!("{prefix}-field"))
                .label("Field")
                .kind(InputKind::Select)
                .value(&filter.field)
                .options(choices),
        )?);
        if let Some(field) = selected {
            let ops = crate::list_fields::operators(&field.kind);
            body.push(&render(
                &Field::in_form("condition", "operator")
                    .id(format!("{prefix}-operator"))
                    .label("Condition")
                    .kind(InputKind::Select)
                    .value(&filter.operator)
                    .options(
                        ops.iter()
                            .map(|(key, label)| Choice::new(*label, *key))
                            .collect(),
                    ),
            )?);
            let errors = page
                .filter_errors
                .get(index)
                .and_then(Option::as_ref)
                .cloned()
                .into_iter()
                .collect();
            let mut value = Field::in_form("condition", "value")
                .id(format!("{prefix}-value"))
                .label("Value")
                .value(&filter.value)
                .errors(errors);
            value = match &field.kind {
                crate::list_fields::ListKind::Text => value.attr("maxlength", "256"),
                crate::list_fields::ListKind::Number => value.attr("inputmode", "decimal"),
                crate::list_fields::ListKind::Date => {
                    if filter.value.is_empty()
                        || crate::field_contributions::valid_date(&filter.value)
                    {
                        value.kind(InputKind::Date)
                    } else {
                        value.kind(InputKind::Text)
                    }
                }
                crate::list_fields::ListKind::Boolean
                | crate::list_fields::ListKind::Choice { .. } => {
                    let mut choices = vec![Choice::new("Choose a value", "")];
                    choices.extend(field.choices.clone());
                    if !filter.value.is_empty() && !choices.iter().any(|c| c.value == filter.value)
                    {
                        choices.push(Choice::new("Unavailable value", &filter.value));
                    }
                    value.kind(InputKind::Select).options(choices)
                }
                crate::list_fields::ListKind::Choices => {
                    let mut choices = vec![Choice::new(
                        format!("Any {}", field.label.to_lowercase()),
                        "",
                    )];
                    choices.extend(field.choices.clone());
                    if !filter.value.is_empty() && !choices.iter().any(|c| c.value == filter.value)
                    {
                        choices.push(Choice::new("Unavailable value", &filter.value));
                    }
                    value.kind(InputKind::Select).options(choices)
                }
                crate::list_fields::ListKind::Reference => value,
            };
            body.push(&render(&value)?);
        }
        let remove = render(&Button {
            event: "field_filter_remove",
            name: "index",
            value: &index.to_string(),
            body: Html::text("Remove filter"),
            ..Button::default()
        })?;
        result.push(&render(&Form {
            id: &prefix,
            event: "field_filter_change",
            change: true,
            class: "",
            body: render(&Actions {
                class: "grid grid-cols-1 gap-2 sm:grid-cols-3",
                body,
            })?,
            actions: remove,
        })?);
    }
    if state.available.iter().any(|field| field.kind.filterable())
        && state.filters.len() < crate::list_fields::MAX_FILTERS
    {
        result.push(&render(&Button {
            id: "company-field-filter-add",
            event: "field_filter_add",
            body: Html::text("Add field filter"),
            ..Button::default()
        })?);
    }
    Ok(result)
}
