//! Role administration screens (`base/authz.pages`):
//!
//! - `/authz/roles` (operation `roles`, `admin.authz.role.list`): the tenant's
//!   roles, searchable, sortable and paged in SQL.
//! - `/authz/roles/create` (`role-create`, `admin.authz.role.create`): a new
//!   custom role with no capabilities, landing on its detail page.
//! - `/authz/roles/{id}` (`role`, `admin.authz.role.view`): one role, the
//!   capabilities it grants and the principals holding it.
//!
//! The route guard checks each capability on every request and live event.
//! Create asks for an owning company from Tenancy's organisation directory
//! (K15): the picker offers the tenant's unarchived companies, preselects the
//! actor's own, and the write reproves the choice. A custom role whose owner
//! was never bound is labelled "Unowned".
use crate::{
    grants::CreatedRole,
    roles::{self, NewRole, Query, RoleDetails, RoleErrors, RoleSummary, Sort},
    web::{render, Pages, TextCell},
    Reach,
};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{NamedOrganisation, OrganisationSearch, Scope};
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    params, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, ColumnType,
    ColumnsOutcome, CreateButton, Fact, Facts, Field, FilterToolbar, FlashGroup, FlashMap, FlexRow,
    FlexTable, Header, Html, InputKind, ListColumns, ListSpec, ListState, NamedKind, PageCounts,
    PageVariant, Pagination, RecordLink, RecordPicker, RowMode, SectionHeading, SortDir,
    StatusKind, TableEmpty, ToolbarControl,
};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub(crate) fn columns() -> ListColumns {
    let builtins = vec![
        {
            let mut column = BuiltinColumn::new("name", "Label").sortable("name");
            column.sort_id = Some("roles-sort-name".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("code", "Code").sortable("code");
            column.sort_id = Some("roles-sort-code".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("is_system", "Scope").sortable("is_system");
            column.sort_id = Some("roles-sort-is_system".into());
            column
        },
        {
            let mut column = BuiltinColumn::new("capabilities", "Capabilities").right();
            column.kind = ColumnType::Integer;
            column
        },
        {
            let mut column = BuiltinColumn::new("principals", "Principals").right();
            column.kind = ColumnType::Integer;
            column
        },
    ];
    ListColumns::mount("roles", builtins)
        .expect("roles columns")
        .with_record_fields(fields::ALL.iter().copied())
}

pub(crate) fn principal_columns() -> ListColumns {
    let mut principal = BuiltinColumn::new("principal_id", "Principal");
    principal.kind = ColumnType::Integer;
    let mut company = BuiltinColumn::new("company_id", "Company");
    company.kind = ColumnType::Integer;
    ListColumns::mount(
        "role-principals",
        vec![
            BuiltinColumn::new("principal_type", "Type"),
            principal,
            company,
        ],
    )
    .expect("role principal columns")
}

const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];
/// The line under the page title, shared with `Page::description` so page search matches it.
pub(crate) const DESCRIPTION: &str = "Manage roles.";
/// The line under the page title, shared with `Page::description` so page search matches it.
pub(crate) const CREATE_DESCRIPTION: &str = "Create a role for one of your companies.";

/// Every column opens ascending; an unrecognised rows-per-page value falls
/// back to 25 and the URL key stays `page_size`.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: ["name", "code", "is_system", "created_at"]
            .into_iter()
            .map(|key| (key.to_owned(), SortDir::Asc))
            .collect(),
        default_sort: Some("name".into()),
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: "page_size".into(),
        invalid_page_size: bilibi_ui::list_state::InvalidPageSize::Default,
        ..ListSpec::default()
    }
    .shared()
    .expect("role list spec")
});

pub(crate) fn parse(values: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)
}

fn query(state: &ListState) -> Query {
    Query {
        search: state.search.clone(),
        sort: state
            .sort_by
            .as_deref()
            .and_then(Sort::parse)
            .unwrap_or(Sort::Name),
        descending: state.sort_dir == Some(SortDir::Desc),
        page: state.page,
        page_size: state.page_size,
    }
}

/// System roles ship with the platform; every other role is the tenant's own.
fn scope_badge(role: &RoleSummary) -> Badge<'static> {
    if role.is_system {
        Badge::status(BadgeKind::Neutral, "System")
    } else if role.company_id.is_none() {
        Badge::status(BadgeKind::Warning, "Unowned")
    } else {
        Badge::status(BadgeKind::Success, "Custom")
    }
}

#[derive(Template)]
#[template(
    source = r#"{{ link }}{% if !description.is_empty() %}<p class="text-xs text-ink-subtle">{{ description }}</p>{% endif %}"#,
    ext = "html"
)]
struct NameCell<'a> {
    link: Html,
    description: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"{{ scope }}{% if grant_all %}{{ grants_all }}{% endif %}"#,
    ext = "html"
)]
struct ScopeCell {
    scope: Html,
    grant_all: bool,
    grants_all: Html,
}

#[derive(Template)]
#[template(
    source = r#"<span class="tabular-nums text-ink-muted">{% if grant_all %}<span title="This role can do everything, including anything added later.">All</span>{% else %}{{ count }}{% endif %}</span>"#,
    ext = "html"
)]
struct CapabilityCountCell {
    grant_all: bool,
    count: i64,
}

fn role_row(
    role: &RoleSummary,
    mode: RowMode,
    owner: Option<&NamedOrganisation>,
) -> Result<FlexRow> {
    let mut grants_all = Badge::status(BadgeKind::Warning, "Grants all");
    grants_all.class = "ml-1";
    let mut row = FlexRow::new(role.id.to_string());
    row.dom_id = Some(format!("roles-{}", role.id));
    let cells = vec![
        render(NameCell {
            link: render(RecordLink {
                workspace: false,
                kind: "",
                record_id: &row.key,
                href: &format!("/authz/roles/{}", role.id),
                class: "font-medium text-ink-strong hover:underline",
                body: Html::text(&role.name),
            })?,
            description: if mode == RowMode::Normal {
                &role.description
            } else {
                ""
            },
        })?,
        render(TextCell {
            class: "font-mono text-xs text-ink-muted",
            text: role.code.as_deref().unwrap_or_default(),
        })?,
        render(ScopeCell {
            scope: render(scope_badge(role))?,
            grant_all: role.grant_all,
            grants_all: render(grants_all)?,
        })?,
        render(CapabilityCountCell {
            grant_all: role.grant_all,
            count: role.capability_count,
        })?,
        render(TextCell {
            class: "tabular-nums text-ink-muted",
            text: &role.principal_count.to_string(),
        })?,
    ];
    for (id, cell) in ["name", "code", "is_system", "capabilities", "principals"]
        .into_iter()
        .zip(cells)
    {
        row = row.slot(id, cell);
    }
    row = row
        .slot("company_id", Html::text(&owner_name(role, owner)))
        .slot(
            "grant_all",
            Html::text(if role.grant_all { "Yes" } else { "No" }),
        );
    Ok(row)
}

fn owner_name(role: &RoleSummary, owner: Option<&NamedOrganisation>) -> String {
    match (owner, role.company_id) {
        (Some(owner), _) => owner.name.clone(),
        (None, Some(id)) => format!("Company {id}"),
        (None, None) => "—".to_owned(),
    }
}

impl Pages {
    pub(crate) async fn roles_view(
        &self,
        db: &Db,
        scope: &Scope,
        state: &mut ListState,
        columns: &ListColumns,
    ) -> Result<String> {
        let client = db.get().await?;
        let can_create = crate::decide(&**client, scope, roles::CREATE)
            .await?
            .allowed;
        let companies = self.visible_companies(client, scope).await?;
        let mut page = roles::list(&**client, scope, &companies, &query(state)).await?;
        // An out-of-range page (a stale link, a narrower search) lands on the
        // last real page instead of an empty one with no pager.
        if state.clamp_to_last_page(page.total_entries.div_ceil(state.page_size), true) {
            page = roles::list(&**client, scope, &companies, &query(state)).await?;
        }
        let actions = if can_create {
            render(CreateButton {
                noun: "Role",
                href: "/authz/roles/create",
                id: "roles-create",
                ..CreateButton::default()
            })?
        } else {
            Html::EMPTY
        };
        let mut html = render(Header {
            title: Html::text("Roles"),
            subtitle: DESCRIPTION,
            title_actions: Html::EMPTY,
            actions,
        })?;
        let form = state.filters_form();
        let mut toolbar = FilterToolbar::new(
            "roles-filters",
            vec![ToolbarControl::search(
                "roles-search",
                "search",
                "Search roles",
                &form["search"],
                "Search name, code or description",
            )],
        );
        toolbar.event = "search";
        html.push(&render(toolbar)?);
        let mut owners = HashMap::new();
        if columns.visible_ids().contains(&"company_id") {
            for id in page.entries.iter().filter_map(|role| role.company_id) {
                if let (false, Ok(organisation)) =
                    (owners.contains_key(&id), OrganisationId::new(id))
                {
                    owners.insert(
                        id,
                        self.parties
                            .organisation_name(&**client, scope, organisation)
                            .await?,
                    );
                }
            }
        }
        let mut rows = Vec::with_capacity(page.entries.len());
        for role in &page.entries {
            let owner = role
                .company_id
                .and_then(|id| owners.get(&id))
                .and_then(Option::as_ref);
            rows.push(role_row(role, columns.mode(), owner)?);
        }
        let mut table = FlexTable::new("roles", columns.flex_columns(), rows)
            .sorted(state.sort_by.as_deref(), state.sort_dir);
        table.zoom = columns.zoom;
        table.suggestions = columns.flex_suggestions();
        table.add_query = &columns.add_query;
        table.caption = "Roles";
        table.framed = false;
        if page.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                &if state.search.is_empty() {
                    "No roles to show.".to_owned()
                } else {
                    format!("No roles match {}.", state.search)
                },
            )));
        }
        let mut card = render(table)?;
        let mut pagination = Pagination::new(
            "roles-pagination",
            PageCounts::new(state.page, state.page_size, page.total_entries),
            &PAGE_SIZES,
        );
        pagination.filters_event = "search";
        card.push(&render(pagination)?);
        html.push(&render(Card {
            id: "roles-card",
            inner_class: "p-0",
            body: card,
            ..Card::default()
        })?);
        Ok(render(bilibi_ui::Page {
            id: "roles-index",
            body: html,
            ..bilibi_ui::Page::default()
        })?
        .as_str()
        .to_owned())
    }

    pub(crate) async fn role_view(
        &self,
        db: &Db,
        scope: &Scope,
        id: i64,
        columns: &ListColumns,
    ) -> Result<(String, String)> {
        let client = db.get().await?;
        let companies = self.visible_companies(client, scope).await?;
        // Another tenant's id and a missing id are the same answer.
        let details = roles::get(&**client, scope, &companies, id)
            .await?
            .ok_or(Error::NotFound)?;
        let owner = match details
            .role
            .company_id
            .and_then(|id| OrganisationId::new(id).ok())
        {
            Some(id) => self.parties.organisation_name(&**client, scope, id).await?,
            None => None,
        };
        let can_copy = copyable(&details)?
            && crate::decide(&**client, scope, roles::CREATE)
                .await?
                .allowed;
        Ok((
            render_role(&details, owner.as_ref(), columns, can_copy)?,
            details.role.name,
        ))
    }
    async fn visible_companies(
        &self,
        client: &tokio_postgres::Client,
        scope: &Scope,
    ) -> Result<Vec<i64>> {
        self.grants.visible_companies(client, scope).await
    }
}

#[derive(Template)]
#[template(
    source = r#"{% if grant_all %}<p id="role-grant-all" class="mt-1 text-xs text-ink-subtle">This role can do everything, including anything added later.</p>{% endif %}{% if !capabilities.is_empty() %}<ul id="role-capabilities" class="mt-2 flex flex-wrap gap-1.5">{% for capability in capabilities %}<li class="rounded-md bg-surface-sunken px-2 py-1 font-mono text-xs text-ink-muted">{{ capability.key }}{% if capability.reach != Reach::All %}<span class="ml-1.5 font-sans text-ink-subtle">· {{ capability.reach.label() }}</span>{% endif %}</li>{% endfor %}</ul>{% elif !grant_all %}<p class="ui-inset mt-2 rounded-xl border border-line bg-surface px-4 text-center text-sm text-ink-muted">This role grants no permissions.</p>{% endif %}"#,
    ext = "html"
)]
struct CapabilityList<'a> {
    grant_all: bool,
    capabilities: &'a [crate::roles::Granted],
}

fn section(id: &str, card: &str, title: &str, body: Html) -> Result<Html> {
    let mut inner = render(SectionHeading {
        id,
        title,
        ..SectionHeading::default()
    })?;
    inner.push(&body);
    render(Card {
        id: card,
        class: "ui-before",
        role: "region",
        labelledby: id,
        body: inner,
        ..Card::default()
    })
}

/// Whether Create role can start from this role. A grant-all role has
/// nothing to copy: its copy would be a new full-access role, which Create
/// role never makes. A role holding a portal permission is for customer
/// accounts, and Create role makes staff roles only.
fn copyable(details: &RoleDetails) -> Result<bool> {
    let vocabulary = crate::vocabulary()?;
    Ok(!details.role.grant_all
        && !details.capabilities.iter().any(|granted| {
            vocabulary
                .capabilities
                .get(granted.key.as_str())
                .is_some_and(|owned| owned.definition.audience == crate::Audience::Portal)
        }))
}

fn render_role(
    details: &RoleDetails,
    owner: Option<&NamedOrganisation>,
    columns: &ListColumns,
    can_copy: bool,
) -> Result<String> {
    let role = &details.role;
    let owner_name = owner_name(role, owner);
    let mut back = Html::EMPTY;
    if can_copy {
        let href = format!("/authz/roles/create?copy={}", role.id);
        back.push(&render(Button {
            variant: ButtonVariant::Secondary,
            href: &href,
            id: "role-copy",
            body: Html::text("Copy"),
            ..Button::default()
        })?);
    }
    back.push(&render(BackLink {
        href: "/authz/roles",
        id: "role-back",
        title: "Back to roles",
        ..BackLink::default()
    })?);
    let mut html = render(Header {
        title: Html::text(&role.name),
        subtitle: role.code.as_deref().unwrap_or_default(),
        actions: back,
        ..Header::default()
    })?;
    let description = if role.description.is_empty() {
        "—"
    } else {
        &role.description
    };
    let facts = render(Facts {
        items: vec![
            Fact {
                title: fields::get("is_system").label,
                value: render(scope_badge(role))?,
                ..Fact::default()
            },
            Fact {
                title: fields::get("description").label,
                value: Html::text(description),
                ..Fact::default()
            },
            Fact {
                title: fields::get("company_id").label,
                value: Html::text(&owner_name),
                ..Fact::default()
            },
            Fact {
                title: fields::get("grant_all").label,
                value: Html::text(if role.grant_all { "Yes" } else { "No" }),
                ..Fact::default()
            },
        ],
        ..Facts::default()
    })?;
    html.push(&section(
        "role-details-heading",
        "role-summary",
        "Role Details",
        facts,
    )?);
    html.push(&section(
        "role-capabilities-heading",
        "role-capabilities-card",
        "Capabilities",
        render(CapabilityList {
            grant_all: role.grant_all,
            capabilities: &details.capabilities,
        })?,
    )?);
    let rows = details
        .principals
        .iter()
        .map(|user| {
            let mut row = FlexRow::new(user.to_string())
                .slot(
                    "principal_type",
                    render(Badge::status(BadgeKind::Neutral, "User"))?,
                )
                .slot(
                    "principal_id",
                    render(TextCell {
                        class: "tabular-nums text-ink-muted",
                        text: &user.to_string(),
                    })?,
                )
                .slot(
                    "company_id",
                    render(TextCell {
                        class: "tabular-nums text-ink-muted",
                        text: "—",
                    })?,
                );
            row.dom_id = Some(format!("principal-role-{user}"));
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut principals = FlexTable::new("role-principals", columns.flex_columns(), rows);
    principals.zoom = columns.zoom;
    principals.suggestions = columns.flex_suggestions();
    principals.add_query = &columns.add_query;
    principals.caption = "Principals";
    if details.principals.is_empty() {
        principals.empty = Some(TableEmpty::Content(Html::text("Nobody has this role yet.")));
    }
    html.push(&section(
        "role-principals-heading",
        "role-principals-card",
        "Principals",
        render(principals)?,
    )?);
    Ok(render(bilibi_ui::Page {
        variant: PageVariant::Detail,
        body: html,
        ..bilibi_ui::Page::default()
    })?
    .as_str()
    .to_owned())
}

#[derive(Template)]
#[template(
    source = r#"<form id="role-form" data-preserve-newer-draft{% if created %} data-draft-saved{% endif %} data-event="role-change" data-change data-submit-event="create-role" class="ui-form"><section class="ui-inset rounded-xl border border-line bg-surface px-6">{{ company }}{{ name }}{{ code }}{{ description }}</section><section class="ui-inset rounded-xl border border-line bg-surface px-6">{{ permissions_heading }}{{ permission_search }}{{ permissions }}</section><div class="flex items-center justify-end gap-3"><a id="role-cancel" href="/authz/roles" class="text-sm font-medium text-ink-muted hover:text-ink">Cancel</a>{{ save }}</div></form>"#,
    ext = "html"
)]
struct RoleForm {
    created: bool,
    company: Html,
    name: Html,
    code: Html,
    description: Html,
    permissions_heading: Html,
    permission_search: Html,
    permissions: Html,
    save: Html,
}

/// Companies as the create form's picker names them.
const COMPANY: NamedKind<'static> = NamedKind {
    kind: "core/company",
    prefix: "company",
    label: "Company",
    page: Some("/companies"),
};

/// The rule's messages ("can't be blank") as sentences that name their
/// field ("Label can't be blank."), as every form shows them.
fn sentences(label: &str, errors: &[String]) -> Vec<String> {
    errors
        .iter()
        .map(|message| bilibi_ui::error_sentence(label, message))
        .collect()
}

/// The owner company picker: the chosen company, or the typed text and the
/// companies it finds, never a list of every company.
fn render_create(
    role: &NewRole,
    picker: &CompanyPicker,
    errors: &RoleErrors,
    created: bool,
    permission_search: &str,
    permissions: bilibi_ui::PermissionChoices,
    copied: Option<&str>,
) -> Result<String> {
    let field = |key: &str, label: &str, value: &str, errors: &[String]| {
        Field::in_form("role", key)
            .label(label)
            .value(value)
            .errors(sentences(label, errors))
    };
    let company_value = picker
        .chosen
        .as_ref()
        .map_or_else(String::new, |(id, _)| format!("{}:{id}", COMPANY.prefix));
    let company = RecordPicker::named(
        COMPANY,
        "role-company-scope",
        "role",
        "company_id",
        "Company",
        &picker.query,
        &picker.hits,
        picker
            .chosen
            .as_ref()
            .map(|(id, name)| (*id, name.as_str())),
        ("", ""),
        sentences("Company", &errors.company_id),
    )
    .form_choice(Field::in_form("role", "company_id").value(&company_value))
    .hint("Select the company that this role is for.");
    let mut html = render(FlashGroup {
        id: "flash-group",
        flash: FlashMap {
            success: if created { "Role created." } else { "" },
            ..FlashMap::default()
        },
    })?;
    let copy_subtitle = copied.map(|name| {
        format!("Starts with the permissions of {name} that you can give. Name the new role, then change what it can do.")
    });
    html.push(&render(Header {
        title: Html::text("Create role"),
        subtitle: copy_subtitle.as_deref().unwrap_or(CREATE_DESCRIPTION),
        actions: render(BackLink {
            href: "/authz/roles",
            id: "role-back",
            title: "Back to roles",
            ..BackLink::default()
        })?,
        ..Header::default()
    })?);
    html.push(&render(RoleForm {
        created,
        company: render(company)?,
        name: render(
            field("name", "Label", &role.name, &errors.name).hint("Example: Sales Manager").attr("data-debounce", "300"),
        )?,
        code: render(field("code", "Code", &role.code, &errors.code).attr("data-debounce", "300").attr("data-edited-marker", "code_edited").hint(
            "Lowercase letters, digits and underscores; must be unique; example: sales_manager",
        ))?,
        description: render(
            field(
                "description",
                "Description",
                &role.description,
                &errors.description,
            )
            .kind(InputKind::Textarea)
            .hint("Describe who should get this role."),
        )?,
        permissions_heading: render(SectionHeading { title: "Permissions", ..SectionHeading::default() })?,
        permission_search: render(Field::in_form("role", "permission_search").label("Search permissions").value(permission_search).attr("data-debounce", "300").attr("data-change-on-enter", "true"))?,
        permissions: render(permissions)?,
        save: render(Button {
            variant: ButtonVariant::Primary,
            id: "role-save",
            button_type: "submit",
            working: "Creating...",
            body: Html::text("Create role"),
            ..Button::default()
        })?,
    })?);
    Ok(render(bilibi_ui::Page {
        id: "role-create-page",
        variant: PageVariant::Form,
        body: html,
        ..bilibi_ui::Page::default()
    })?
    .as_str()
    .to_owned())
}

/// The first paint shows the same picker and preselection the mounted form
/// will, so nothing changes under the reader when the socket attaches.
pub(crate) async fn create_view(
    db: &Db,
    pages: &Pages,
    scope: &Scope,
    query: &HashMap<String, String>,
) -> Result<String> {
    let form = RoleCreate::mount(db, pages.clone(), scope, query).await?;
    let picker = form.picker(db, scope).await?;
    render_create(
        &form.role,
        &picker,
        &form.errors,
        false,
        &form.permission_search,
        form.permission_choices(db, scope).await?,
        form.copied.as_deref(),
    )
}

/// Filters, sorting and paging stay in the URL for links and Back; column
/// arrangement and density stay in the mounted screen.
pub(crate) struct Roles {
    pub(crate) pages: Pages,
    pub(crate) state: ListState,
    pub(crate) columns: ListColumns,
}

impl LiveState<Scope, Error> for Roles {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.state = parse(values)?,
                LiveInput::Event(value) => {
                    let get = |key: &str| value.get(key).and_then(|v| v.as_str());
                    match get("type") {
                        Some("search") => self.state.apply_filters(
                            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        ),
                        Some("sort") => {
                            if !self.state.next_sort(get("sort").unwrap_or_default()) {
                                return Err(Error::Invalid);
                            }
                        }
                        Some("grid") => {
                            let values = value
                                .as_object()
                                .into_iter()
                                .flatten()
                                .filter_map(|(key, value)| {
                                    Some((key.clone(), value.as_str()?.to_owned()))
                                })
                                .collect();
                            if let ColumnsOutcome::Sort(key) = self.columns.handle(&values) {
                                if !self.state.next_sort(&key) {
                                    return Err(Error::Invalid);
                                }
                            }
                        }
                        Some("page") => self.state.put_page(get("page")),
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            let html = self
                .pages
                .roles_view(db, request.scope, &mut self.state, &self.columns)
                .await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                ..LiveBody::default()
            })
        })
    }
}

/// Mounted detail state; a refresh re-reads the role, so a grant change made
/// elsewhere shows on the next update.
pub(crate) struct RoleShow {
    pub(crate) pages: Pages,
    pub(crate) id: i64,
    pub(crate) columns: ListColumns,
}

impl LiveState<Scope, Error> for RoleShow {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    if value.get("type").and_then(|value| value.as_str()) != Some("grid") {
                        return Err(Error::Invalid);
                    }
                    let values = value
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                        .collect();
                    self.columns.handle(&values);
                }
            }
            let (html, _name) = self
                .pages
                .role_view(db, request.scope, self.id, &self.columns)
                .await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum CreateEvent {
    CreateRole {
        #[serde(rename = "role[company_id]", default)]
        company_id: String,
        #[serde(rename = "role[company_id_search]", default)]
        company_search: String,
        #[serde(rename = "role[name]", default)]
        name: String,
        #[serde(rename = "role[code]", default)]
        code: String,
        #[serde(rename = "role[description]", default)]
        description: String,
        #[serde(default)]
        code_edited: bool,
        #[serde(rename = "role[permission_search]", default)]
        permission_search: String,
        #[serde(rename = "capability_keys[]", default)]
        capabilities: Vec<String>,
    },
    RoleChange {
        #[serde(rename = "role[company_id]", default)]
        company_id: String,
        #[serde(rename = "role[company_id_search]", default)]
        company_search: String,
        #[serde(rename = "role[name]", default)]
        name: String,
        #[serde(rename = "role[code]", default)]
        code: String,
        #[serde(rename = "role[description]", default)]
        description: String,
        #[serde(default)]
        code_edited: bool,
        #[serde(rename = "role[permission_search]", default)]
        permission_search: String,
        #[serde(rename = "capability_keys[]", default)]
        capabilities: Vec<String>,
    },
    ClearFlash {
        key: String,
    },
}

/// Mounted create form. The form keeps what was typed while it is refused;
/// a created role lands on its detail page, which is where its capabilities
/// are read, or on the list, or back here with a cleared form for an actor
/// who may open neither. The owner company is found by search, and the chosen
/// one is read again after each submission, so a company that left scope
/// meanwhile is refused as a field error, as in the source.
pub(crate) struct RoleCreate {
    pub(crate) pages: Pages,
    pub(crate) role: NewRole,
    /// The owner company's search text; its hits are read on each view.
    pub(crate) company_query: String,
    pub(crate) errors: RoleErrors,
    pub(crate) created: bool,
    editing_code: bool,
    permission_search: String,
    selected_capabilities: Vec<String>,
    /// The name of the role `?copy=<id>` started from.
    copied: Option<String>,
}
/// The owner company picker's state for one view.
pub(crate) struct CompanyPicker {
    query: String,
    hits: Vec<(i64, String)>,
    chosen: Option<(i64, String)>,
}
impl RoleCreate {
    /// `?copy=<id>` starts from that role's permissions (Copy on a role's
    /// page), for an actor who may read the role, less any the picker does
    /// not offer this actor, so every selected one can be seen and unticked.
    /// The label stays empty, and saving is the same audited create with the
    /// same checks, so the copy is a custom role the tenant edits.
    pub(crate) async fn mount(
        db: &Db,
        pages: Pages,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        // Belimbing preselects nothing; the actor's current workplace is the one
        // choice that is certainly in scope, so it is offered first.
        let own = match scope.current_company() {
            Some(id) => {
                let ids = [id];
                Self::companies(db, &pages, scope, OrganisationSearch::among(&ids))
                    .await?
                    .first()
                    .map(|company| company.id.get())
            }
            None => None,
        };
        let role = NewRole {
            company_id: own,
            ..NewRole::default()
        };
        let mut form = Self {
            pages,
            role,
            company_query: String::new(),
            errors: RoleErrors::default(),
            created: false,
            editing_code: false,
            permission_search: String::new(),
            selected_capabilities: Vec::new(),
            copied: None,
        };
        if let Some(id) = query.get("copy") {
            let id = params::positive_id(Some(id)).ok_or(Error::NotFound)?;
            let client = db.get().await?;
            crate::authorize_key(&**client, scope, roles::VIEW).await?;
            let companies = form
                .pages
                .grants
                .visible_companies(&**client, scope)
                .await?;
            // Another tenant's id, a missing id and a role Copy is not shown
            // for are the same answer: there is nothing here to copy.
            let source = roles::get(&**client, scope, &companies, id)
                .await?
                .ok_or(Error::NotFound)?;
            if !copyable(&source)? {
                return Err(Error::NotFound);
            }
            let offered = form.visible_permissions(db, scope).await?;
            form.selected_capabilities = source
                .capabilities
                .into_iter()
                .map(|granted| granted.key)
                .filter(|key| offered.iter().any(|option| &option.key == key))
                .collect();
            form.copied = Some(source.role.name);
        }
        Ok(form)
    }
    async fn permission_choices(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<bilibi_ui::PermissionChoices> {
        let options = self.visible_permissions(db, scope).await?;
        Ok(bilibi_ui::PermissionChoices {
            hidden_selected: self
                .selected_capabilities
                .iter()
                .filter(|key| !options.iter().any(|option| &option.key == *key))
                .cloned()
                .collect(),
            options,
            search: self.permission_search.clone(),
            selected_count: self.selected_capabilities.len(),
        })
    }

    async fn visible_permissions(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<Vec<bilibi_ui::PermissionChoice>> {
        let client = db.get().await?;
        if !crate::decide(&**client, scope, "admin.authz.role.update")
            .await?
            .allowed
        {
            return Ok(Vec::new());
        }
        let effective =
            crate::effective_capabilities_in_company(&**client, scope, scope.user(), None).await?;
        let operator = match scope.impersonator() {
            Some(operator) => Some(
                crate::effective_capabilities_in_company(&**client, scope, operator.user(), None)
                    .await?,
            ),
            None => None,
        };
        let query = self.permission_search.trim().to_lowercase();
        Ok(crate::vocabulary()?
            .capabilities
            .iter()
            .filter(|(key, cap)| {
                cap.definition.audience != crate::Audience::Portal
                    && cap.definition.audience != crate::Audience::Owner
                    && effective.reaches(key, Reach::All)
                    && operator
                        .as_ref()
                        .is_none_or(|held| held.reaches(key, Reach::All))
                    && key.to_lowercase().contains(&query)
            })
            .map(|(key, _)| bilibi_ui::PermissionChoice {
                key: (*key).to_owned(),
                dom_id: key.replace('.', "-"),
                checked: self
                    .selected_capabilities
                    .iter()
                    .any(|selected| selected == key),
            })
            .collect())
    }

    /// The tenant's unarchived companies `search` finds: an archived one is
    /// read-only and create would refuse it, so the picker never offers it.
    async fn companies(
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        search: OrganisationSearch<'_>,
    ) -> Result<Vec<NamedOrganisation>> {
        let client = db.get().await?;
        pages
            .parties
            .find_organisations(&**client, scope, search)
            .await
    }
    /// Whether `id` is a company the picker would offer.
    async fn offered(&self, db: &Db, scope: &Scope, id: i64) -> Result<Option<NamedOrganisation>> {
        let Ok(id) = OrganisationId::new(id) else {
            return Ok(None);
        };
        let ids = [id];
        Ok(
            Self::companies(db, &self.pages, scope, OrganisationSearch::among(&ids))
                .await?
                .into_iter()
                .next(),
        )
    }
    pub(crate) async fn picker(&self, db: &Db, scope: &Scope) -> Result<CompanyPicker> {
        let chosen = match self.role.company_id {
            Some(id) => self
                .offered(db, scope, id)
                .await?
                .map(|company| (company.id.get(), company.name)),
            None => None,
        };
        let hits = if chosen.is_none() && !self.company_query.trim().is_empty() {
            Self::companies(
                db,
                &self.pages,
                scope,
                OrganisationSearch::text(&self.company_query),
            )
            .await?
            .into_iter()
            .map(|company| (company.id.get(), company.name))
            .collect()
        } else {
            Vec::new()
        };
        Ok(CompanyPicker {
            query: self.company_query.clone(),
            hits,
            chosen,
        })
    }
}

impl LiveState<Scope, Error> for RoleCreate {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                // `?copy=<id>` was read at mount; the form now holds the copy.
                LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    match serde_json::from_value::<CreateEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        CreateEvent::RoleChange {
                            company_id,
                            company_search,
                            name,
                            code,
                            description,
                            code_edited,
                            permission_search,
                            mut capabilities,
                        } => {
                            capabilities.sort_unstable();
                            capabilities.dedup();
                            self.selected_capabilities = capabilities;
                            self.permission_search = permission_search;
                            // A changed code is a deliberate override of the suggestion.
                            if code_edited {
                                self.editing_code = true;
                            }
                            let company_id = COMPANY.picked(&company_id);
                            if company_id != self.role.company_id {
                                self.errors.company_id.clear();
                            }
                            self.role = NewRole {
                                company_id,
                                name,
                                code,
                                description,
                            };
                            if !self.editing_code {
                                self.role.code = roles::suggested_code(&self.role.name);
                            }
                            self.company_query = company_search;
                        }
                        CreateEvent::CreateRole {
                            company_id,
                            company_search,
                            name,
                            code,
                            description,
                            code_edited,
                            permission_search,
                            mut capabilities,
                        } => {
                            capabilities.sort_unstable();
                            capabilities.dedup();
                            self.selected_capabilities = capabilities;
                            self.permission_search = permission_search;
                            self.created = false;
                            self.company_query = company_search;
                            let company_id = COMPANY.picked(&company_id);
                            if code_edited {
                                self.editing_code = true;
                            }
                            self.role = NewRole {
                                company_id,
                                name: name.trim().to_owned(),
                                code: code.trim().to_owned(),
                                description: description.trim().to_owned(),
                            };
                            if !self.editing_code {
                                self.role.code = roles::suggested_code(&self.role.name);
                            }
                            // The source's `validate_inclusion`: a value the
                            // picker never offered is a field error.
                            let offered = match company_id {
                                Some(id) => self.offered(db, request.scope, id).await?.is_some(),
                                None => false,
                            };
                            let outcome = if company_id.is_some() && !offered {
                                let mut errors = roles::validate(&self.role);
                                errors
                                    .company_id
                                    .push("is not a company you can create roles for".into());
                                CreatedRole::Refused(errors)
                            } else {
                                let errors = roles::validate(&self.role);
                                if !errors.is_empty() {
                                    CreatedRole::Refused(errors)
                                } else {
                                    let input = serde_json::json!({"company_id": self.role.company_id, "name": self.role.name, "code": self.role.code, "description": self.role.description, "capabilities": self.selected_capabilities});
                                    match self
                                        .pages
                                        .writer
                                        .get()?
                                        .submit(
                                            db,
                                            request.scope,
                                            request.credential,
                                            "create-role",
                                            "base.authz_agent.role.create",
                                            input,
                                        )
                                        .await
                                    {
                                        Ok(result) => CreatedRole::Created(
                                            result["result"]["role_id"]
                                                .as_i64()
                                                .ok_or(Error::Internal)?,
                                        ),
                                        Err(crate::PageWriteError::Fields(mut fields)) => {
                                            CreatedRole::Refused(RoleErrors {
                                                company_id: fields
                                                    .remove("company_id")
                                                    .unwrap_or_default(),
                                                name: fields.remove("name").unwrap_or_default(),
                                                code: fields.remove("code").unwrap_or_default(),
                                                description: fields
                                                    .remove("description")
                                                    .unwrap_or_default(),
                                            })
                                        }
                                        Err(crate::PageWriteError::Backend(error)) => {
                                            return Err(error)
                                        }
                                    }
                                }
                            };
                            match outcome {
                                CreatedRole::Refused(errors) => self.errors = errors,
                                CreatedRole::Created(id) => {
                                    let client = db.get().await?;
                                    for (key, to) in [
                                        (roles::VIEW, format!("/authz/roles/{id}")),
                                        (roles::LIST, "/authz/roles".to_owned()),
                                    ] {
                                        if crate::decide(&**client, request.scope, key)
                                            .await?
                                            .allowed
                                        {
                                            return Ok(LiveBody {
                                                redirect: Some(to),
                                                flash: Some((
                                                    StatusKind::Success,
                                                    "Role created.".into(),
                                                )),
                                                ..LiveBody::default()
                                            });
                                        }
                                    }
                                    self.role = NewRole::default();
                                    self.company_query.clear();
                                    self.editing_code = false;
                                    self.permission_search.clear();
                                    self.selected_capabilities.clear();
                                    self.copied = None;
                                    self.errors = RoleErrors::default();
                                    self.created = true;
                                }
                            }
                        }
                        CreateEvent::ClearFlash { key } => {
                            if key == "success" {
                                self.created = false;
                            }
                        }
                    }
                }
            }
            let picker = self.picker(db, request.scope).await?;
            Ok(LiveBody {
                html: render_create(
                    &self.role,
                    &picker,
                    &self.errors,
                    self.created,
                    &self.permission_search,
                    self.permission_choices(db, request.scope).await?,
                    self.copied.as_deref(),
                )?,
                ..LiveBody::default()
            })
        })
    }
}

// Role facts, shared with the roles list columns.
bilibi_ui::record_fields! { "base/authz", pub(crate) mod fields {
    NAME: bilibi_ui::RecordField::new("name", "Label", bilibi_ui::RecordFieldType::String),
    CODE: bilibi_ui::RecordField::new("code", "Code", bilibi_ui::RecordFieldType::String),
    SCOPE: bilibi_ui::RecordField::new("is_system", "Scope", bilibi_ui::RecordFieldType::Boolean),
    COMPANY: bilibi_ui::RecordField::new("company_id", "Owning company", bilibi_ui::RecordFieldType::String),
    GRANT_ALL: bilibi_ui::RecordField::new("grant_all", "Grants all capabilities", bilibi_ui::RecordFieldType::Boolean),
    DESCRIPTION: bilibi_ui::RecordField::new("description", "Description", bilibi_ui::RecordFieldType::String).excluded("Long text"),
} }
