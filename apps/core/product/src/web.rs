use crate::{Price, Product, Products, CODE_HINT, MANAGE, PAGES, PRICES_MANAGE};
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::{PageColumns, PageViews};
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Viewer, EMBEDS},
    Contribution,
};
use bilibi_tenancy::Scope;
use bilibi_ui::{page::*, *};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/product",
    static PRODUCTS = bilibi_table_columns::TableColumns::new("core_products");
    static PRICES = bilibi_table_columns::TableColumns::new("core_product_prices")
        .labels(&[("selling_company", "Sold by")])
        .references(&[("currency", "currencies"), ("selling_company", "companies")])
        .exclude(&[("product_id", "Every row is of the product this page shows")]);
}

const SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: [
            ("code".into(), SortDir::Asc),
            ("name".into(), SortDir::Asc),
            ("kind".into(), SortDir::Asc),
            ("base_unit".into(), SortDir::Asc),
            ("category".into(), SortDir::Asc),
            ("status".into(), SortDir::Asc),
        ]
        .into(),
        default_sort: Some("name".into()),
        page_sizes: SIZES.to_vec(),
        filters: [
            (
                "status".into(),
                Filter::one_of(&["", "active", "retired"], ""),
            ),
            ("category".into(), Filter::string("")),
        ]
        .into(),
        omit_defaults: true,
        omit_blank: vec!["search".into(), "category".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("product list spec")
});
#[derive(Clone)]
pub(crate) struct RecordPanel {
    id: String,
    embed: &'static str,
    access: Access,
}
pub(crate) fn record_panels() -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    let mut panels = Vec::new();
    for c in inventory::iter::<Contribution>
        .into_iter()
        .filter(|c| c.consumer == EMBEDS)
    {
        let e = c.get::<Embed>()?;
        if matches!(
            e.context,
            EmbedContext::Record {
                kind: "core/product"
            }
        ) {
            panels.push(RecordPanel {
                id: format!("product-panel-{}", c.id.replace(['.', '/'], "-")),
                embed: c.id,
                access: e.access,
            });
        }
    }
    panels.sort_by(|a, b| a.embed.cmp(b.embed));
    Ok(panels)
}
#[derive(Clone)]
pub(crate) struct Pages {
    pub products: Arc<Products>,
    pub parties: Arc<bilibi_tenancy::PartyProofs>,
    pub contracts: Arc<PageContracts>,
    pub panels: Vec<RecordPanel>,
    pub views: Arc<PageViews>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}
impl Pages {
    fn state(&self, r: &PageRequest<'_, Scope>) -> Result<State> {
        let id = if r.operation == "record" {
            Some(
                r.path
                    .get("id")
                    .and_then(|s| s.parse().ok())
                    .filter(|v: &i64| *v > 0)
                    .ok_or(Error::NotFound)?,
            )
        } else if r.operation == "list" {
            None
        } else {
            return Err(Error::NotFound);
        };
        Ok(State {
            pages: self.clone(),
            id,
            framed: r.framed,
            list: ListState::parse(r.query, SPEC.clone()).map_err(|_| Error::Invalid)?,
            // columns: PRODUCTS
            columns: PageColumns::mount(self.views.clone(), "products", cols(false))
                .map(|columns| columns.with_database(&PRODUCTS))
                .map_err(|_| Error::Internal)?,
            // columns: PRICES
            price_columns: PageColumns::mount(self.views.clone(), "product-prices", cols(true))
                .map(|columns| columns.with_database(&PRICES))
                .map_err(|_| Error::Internal)?,
            products: Vec::new(),
            product: None,
            prices: Vec::new(),
            total: 0,
            company: None,
            has_company: false,
            can_manage_desks: false,
            can_manage: false,
            can_price: false,
            company_archived: false,
            currency_choices: Vec::new(),
            panels: Vec::new(),
            draft: None,
            flash: String::new(),
            success: false,
            redirect: None,
            redirect_error: false,
            commits: CommitStates::default(),
            reload: true,
            initial_query: Some(r.query.clone()),
        })
    }
}
impl bilibi_ui::page::Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        Some(if operation == "list" {
            "Products"
        } else {
            "Product"
        })
    }
    fn render<'a>(&'a self, r: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = r.scope.ok_or(Error::Unauthorized)?;
            let mut state = self.state(&r)?;
            let body = state
                .update(LiveRequest {
                    db: r.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title: state.product.as_ref().map(|p| p.name.clone()),
            })
        })
    }
    fn mount<'a>(&'a self, r: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(Some(
                Box::new(self.state(&r)?) as Box<dyn LiveState<Scope, Error>>
            ))
        })
    }
}
fn cols(price: bool) -> Vec<BuiltinColumn> {
    let fields = if price {
        vec![
            ("effective_on", "Applies from"),
            ("currency", "Currency"),
            ("amount", "Amount per base unit"),
        ]
    } else {
        vec![
            ("code", "Code"),
            ("name", "Name"),
            ("kind", "Kind"),
            ("base_unit", "Base unit"),
            ("category", "Category"),
            ("status", "Status"),
        ]
    };
    fields
        .into_iter()
        .map(|(k, v)| {
            if k == "amount" {
                BuiltinColumn::new(k, v).right()
            } else if price {
                BuiltinColumn::new(k, v)
            } else {
                BuiltinColumn::new(k, v).sortable(k)
            }
        })
        .collect()
}
#[derive(Default)]
struct Draft {
    values: HashMap<String, String>,
    errors: BTreeMap<String, Vec<String>>,
}
struct State {
    pages: Pages,
    id: Option<i64>,
    framed: bool,
    list: ListState,
    columns: PageColumns,
    price_columns: PageColumns,
    products: Vec<Product>,
    product: Option<Product>,
    prices: Vec<Price>,
    total: u64,
    company: Option<i64>,
    /// Whether the person can reach any company, so the desk switcher has a choice.
    has_company: bool,
    /// Whether the viewer can open `/users` to assign a desk.
    can_manage_desks: bool,
    can_manage: bool,
    can_price: bool,
    company_archived: bool,
    currency_choices: Vec<Choice>,
    panels: Vec<PanelSpec>,
    draft: Option<Draft>,
    flash: String,
    success: bool,
    redirect: Option<String>,
    redirect_error: bool,
    commits: CommitStates,
    reload: bool,
    initial_query: Option<HashMap<String, String>>,
}
fn render(t: impl Template) -> Result<Html> {
    Html::render(&t).map_err(|_| Error::Internal)
}
fn button(label: &str, event: &str) -> Result<Html> {
    render(Button {
        body: Html::text(label),
        event,
        button_type: "button",
        ..Button::default()
    })
}
fn form_values(v: &Value, ns: &str) -> Result<HashMap<String, String>> {
    params::form_values_checked(v, ns, params::FIELD_LIMIT).map_err(Error::refused)
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
impl State {
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        if let Some(query) = self.initial_query.take() {
            let columns = if self.id.is_some() {
                &mut self.price_columns
            } else {
                &mut self.columns
            };
            columns.from_params(db, scope, &query).await?;
        }
        self.columns.refresh_views(db, scope).await?;
        self.price_columns.refresh_views(db, scope).await?;
        let connection = db.get().await?;
        let client = &**connection;
        let locale = self
            .pages
            .locales
            .resolve(client, scope, None)
            .await?
            .locale;
        let display = self
            .pages
            .display
            .display(client, scope, None, locale)
            .await?;
        let held = bilibi_authz::effective_capabilities(client, scope).await?;
        self.can_manage = held.contains(MANAGE);
        self.can_price = held.contains(PRICES_MANAGE);
        self.company = scope.current_company().map(|id| id.get());
        let limit = self.list.page_size as i64;
        let offset = (self.list.page - 1) as i64 * limit;
        if let Some(id) = self.id {
            if self.company.is_none() {
                self.has_company = !self
                    .pages
                    .parties
                    .reachable_organisations(client, scope)
                    .await?
                    .is_empty();
                self.can_manage_desks =
                    held.contains("admin.user.desk.manage") && held.contains("admin.user.list");
            }
            self.product = Some(self.pages.products.get(client, scope, id).await?);
            if let Some(company) = self.company {
                match self
                    .pages
                    .products
                    .prices(client, scope, id, company, limit, offset)
                    .await
                {
                    Ok((prices, total)) => {
                        let (prices, total) = if self
                            .list
                            .clamp_to_last_page((total as u64).div_ceil(self.list.page_size), true)
                        {
                            self.reload = true;
                            self.pages
                                .products
                                .prices(
                                    client,
                                    scope,
                                    id,
                                    company,
                                    limit,
                                    (self.list.page - 1) as i64 * limit,
                                )
                                .await?
                        } else {
                            (prices, total)
                        };
                        self.reload |= self
                            .prices
                            .iter()
                            .map(|p| p.id)
                            .ne(prices.iter().map(|p| p.id));
                        self.prices = prices;
                        self.total = total as u64;
                    }
                    Err(Error::Forbidden) => {
                        self.prices.clear();
                        self.total = 0;
                        self.company = None;
                        self.can_price = false;
                    }
                    Err(e) => return Err(e),
                }
                // An archived company's prices read and never change.
                self.company_archived = matches!(
                    bilibi_company::require_writable(client, scope, company, false).await,
                    Err(bilibi_company::WriteError::Archived)
                );
                self.can_price = !self.company_archived
                    && permitted(
                        bilibi_company::authorize_work_target(
                            client,
                            scope,
                            company,
                            PRICES_MANAGE,
                        )
                        .await,
                    )?;
            }
            self.currency_choices = self
                .pages
                .products
                .currencies
                .choices(client, scope)
                .await?;
            let viewer = Viewer {
                capabilities: &held,
                operator: permitted(bilibi_tenancy::prove_operator(client, scope).await)?,
                owner: permitted(bilibi_tenancy::prove_owner(client, scope).await)?,
            };
            self.panels = self
                .pages
                .panels
                .iter()
                .filter(|p| p.access.admits(&viewer))
                .map(|p| PanelSpec {
                    id: p.id.clone(),
                    embed: p.embed.into(),
                    path: [
                        ("id".into(), id.to_string()),
                        ("product_id".into(), id.to_string()),
                        ("kinds".into(), "product".into()),
                    ]
                    .into(),
                    query: HashMap::new(),
                })
                .collect();
        } else {
            let (rows, total) = self
                .pages
                .products
                .list(
                    client,
                    scope,
                    &crate::ProductQuery {
                        search: &self.list.search,
                        status: &self.list.filters["status"],
                        category: &self.list.filters["category"],
                        sort: self.list.sort_by.as_deref().unwrap_or("name"),
                        desc: self.list.sort_dir == Some(SortDir::Desc),
                        limit,
                        offset,
                    },
                )
                .await?;
            let (rows, total) = if self
                .list
                .clamp_to_last_page((total as u64).div_ceil(self.list.page_size), true)
            {
                self.reload = true;
                self.pages
                    .products
                    .list(
                        client,
                        scope,
                        &crate::ProductQuery {
                            search: &self.list.search,
                            status: &self.list.filters["status"],
                            category: &self.list.filters["category"],
                            sort: self.list.sort_by.as_deref().unwrap_or("name"),
                            desc: self.list.sort_dir == Some(SortDir::Desc),
                            limit,
                            offset: (self.list.page - 1) as i64 * limit,
                        },
                    )
                    .await?
            } else {
                (rows, total)
            };
            self.reload |= self
                .products
                .iter()
                .map(|p| (p.id, p.version))
                .ne(rows.iter().map(|p| (p.id, p.version)));
            self.products = rows;
            self.total = total as u64;
        }
        db.release();
        if self.reload {
            let (columns, keys) = if self.id.is_some() {
                (
                    &mut self.price_columns,
                    self.prices.iter().map(|p| json!(p.id)).collect::<Vec<_>>(),
                )
            } else {
                (
                    &mut self.columns,
                    self.products
                        .iter()
                        .map(|p| json!(p.id))
                        .collect::<Vec<_>>(),
                )
            };
            columns.load(db, scope, &keys, &display).await?;
            self.reload = false;
        }
        Ok(())
    }
    async fn submit(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<Option<Value>> {
        let result = self
            .pages
            .contracts
            .submit(
                db,
                &Call {
                    scope,
                    credential,
                    event,
                    contract,
                    service: PAGES,
                },
                input,
            )
            .await;
        match result {
            Ok(v) => {
                self.flash = "Product saved.".into();
                self.success = true;
                Ok(Some(v))
            }
            Err(bilibi_agent_api::Error::Backend(
                e @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => Err(e),
            Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
                self.flash = fields
                    .iter()
                    .flat_map(|(k, vs)| vs.iter().map(move |v| summary_sentence(&label(k), v)))
                    .collect::<Vec<_>>()
                    .join(" ");
                self.success = false;
                if let Some(d) = &mut self.draft {
                    d.errors = fields;
                }
                Ok(None)
            }
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => {
                self.flash = "You do not have permission to make this change.".into();
                self.success = false;
                Ok(None)
            }
            Err(e) => {
                self.flash = e.to_string();
                self.success = false;
                Ok(None)
            }
        }
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        v: &Value,
    ) -> Result<()> {
        match text(v, "type") {
            "filters" => {
                self.list.apply_filters(&form_values(v, "filters")?);
                self.reload = true;
            }
            "page" => {
                self.list.put_page(v["page"].as_str());
                self.reload = true;
            }
            "grid" => {
                let query = self.list.to_params();
                let params = PageColumns::event_values(v)?;
                let columns = if self.id.is_some() {
                    &mut self.price_columns
                } else {
                    &mut self.columns
                };
                match columns
                    .handle(
                        db,
                        scope,
                        &params,
                        bilibi_grid::ViewCaller {
                            contracts: &self.pages.contracts,
                            credential,
                            service: "core/product.pages",
                            event: "grid",
                            query,
                        },
                    )
                    .await?
                {
                    bilibi_grid::Outcome::Patch => self.reload = true,
                    bilibi_grid::Outcome::Sort(key) => {
                        if !self.list.next_sort(&key) {
                            return Err(Error::Invalid);
                        }
                        self.reload = true;
                    }
                    bilibi_grid::Outcome::Update | bilibi_grid::Outcome::Noop => {}
                }
            }
            "clear-flash" => self.flash.clear(),
            "new" => {
                if !self.can_manage {
                    self.flash = "You do not have permission to create products.".into();
                    self.success = false;
                    return Ok(());
                }
                let mut values = HashMap::from([("kind".into(), "goods".into())]);
                if self.can_price && self.company.is_some() && !self.currency_choices.is_empty() {
                    let client = db.get().await?;
                    if let Some(base) = self
                        .pages
                        .products
                        .currencies
                        .base(&**client, scope, scope.current_company())
                        .await?
                    {
                        values.insert("currency".into(), base.code);
                    }
                    let locale = self
                        .pages
                        .locales
                        .resolve(&**client, scope, None)
                        .await?
                        .locale;
                    let display = self
                        .pages
                        .display
                        .display(&**client, scope, None, locale)
                        .await?;
                    values.insert(
                        "effective_on".into(),
                        display
                            .clock(None, jiff::Timestamp::now())
                            .today
                            .to_string(),
                    );
                }
                self.draft = Some(Draft {
                    values,
                    ..Draft::default()
                });
                self.flash.clear();
            }
            "close_new" => self.draft = None,
            "create" => {
                let values = form_values(v, "product")?;
                let get = |k: &str| values.get(k).cloned().unwrap_or_default();
                let input = json!({"code":get("code"),"name":get("name"),"kind":get("kind"),"base_unit":get("base_unit"),"category":get("category")});
                let amount = get("amount").trim().to_owned();
                let currency = get("currency");
                let effective_on = get("effective_on");
                self.draft = Some(Draft {
                    values,
                    errors: BTreeMap::new(),
                });
                if let Some(result) = self
                    .submit(
                        db,
                        scope,
                        credential,
                        "create",
                        "core.product.create",
                        input,
                    )
                    .await?
                {
                    let id = result["result"]["id"].as_i64();
                    if !amount.is_empty() {
                        if let (Some(product), Some(company)) = (id, self.company) {
                            let added = self
                                .submit(
                                    db,
                                    scope,
                                    credential,
                                    "create",
                                    "core.product.price.add",
                                    json!({
                                        "product": product,
                                        "company_id": company,
                                        "currency": currency,
                                        "amount": amount,
                                        "effective_on": effective_on,
                                    }),
                                )
                                .await?;
                            self.redirect_error = added.is_none();
                        }
                    }
                    self.redirect = id.map(|id| format!("/products/{id}"));
                    self.draft = None;
                }
            }
            "save_field" => {
                self.reload = true;
                let field = text(v, "field");
                let value = text(v, "value");
                let version = text(v, "version")
                    .parse::<i64>()
                    .map_err(|_| Error::Invalid)?;
                let id = self.id.ok_or(Error::Invalid)?;
                let saved = self
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_field",
                        "core.product.update",
                        json!({"id":id,"version":version,"patch":{field:value}}),
                    )
                    .await?;
                let status = if saved.is_some() {
                    self.flash.clear();
                    CommitStatus::Saved
                } else {
                    CommitStatus::refusal(field, value, &[&self.flash])
                };
                self.commits.put(field, status);
            }
            "add_price" => {
                self.reload = true;
                let values = form_values(v, "price")?;
                let get = |k: &str| values.get(k).cloned().unwrap_or_default();
                let id = self.id.ok_or(Error::Invalid)?;
                let company = get("selling_company")
                    .parse::<i64>()
                    .map_err(|_| Error::Invalid)?;
                self.draft = Some(Draft {
                    values: values.clone(),
                    errors: BTreeMap::new(),
                });
                if self.submit(db, scope,credential,"add_price","core.product.price.add",json!({"product":id,"company_id":company,"currency":get("currency"),"amount":get("amount"),"effective_on":get("effective_on")})).await?.is_some(){self.draft=None;self.flash="Selling price added.".into();}
            }
            _ => return Err(Error::Invalid),
        };
        Ok(())
    }
    fn create_form(&self, d: &Draft, words: &bilibi_grid::RecordWords) -> Result<Html> {
        let field = |k: &str, label: &str| {
            Field::in_form("product", k)
                .id(format!("product-new-{k}"))
                .label(words.field(k, label))
                .value(d.values.get(k).cloned().unwrap_or_default())
                .errors(d.errors.get(k).cloned().unwrap_or_default())
        };
        let rows = vec![
            vec![render(
                field("name", "Name").required().attr("maxlength", "200"),
            )?],
            vec![
                render(
                    field("code", "Code")
                        .hint(CODE_HINT)
                        .attr("maxlength", "64"),
                )?,
                render(
                    field("kind", "Kind")
                        .kind(InputKind::Select)
                        .options(choices(&[("Goods", "goods"), ("Service", "service")]))
                        .required(),
                )?,
            ],
            vec![
                render(
                    field("base_unit", "Base unit")
                        .hint("For example: each, hour or year.")
                        .required()
                        .attr("maxlength", "80"),
                )?,
                render(field("category", "Category").attr("maxlength", "120"))?,
            ],
        ];
        let mut rows = rows;
        if self.can_price && self.company.is_some() && !self.currency_choices.is_empty() {
            rows.push(vec![
                render(field("amount", "Amount per base unit").attr("inputmode", "decimal"))?,
                render(
                    field("currency", "Currency")
                        .kind(InputKind::Select)
                        .options(self.currency_choices.clone()),
                )?,
            ]);
            rows.push(vec![render(
                field("effective_on", "Applies from").kind(InputKind::Date),
            )?]);
        }
        let mut actions = button("Cancel", "close_new")?;
        actions.push(&render(Button {
            body: Html::text("Create product"),
            button_type: "submit",
            working: "Creating…",
            ..Button::default()
        })?);
        let mut body = summary("product-new", &d.errors, Some(words))?;
        body.push(&render(Fields { rows })?);
        let form = render(Form {
            id: "product-create",
            event: "create",
            body,
            actions,
            ..Form::default()
        })?;
        render(Modal {
            id: "product-new-dialog",
            title: "New product",
            cancel_event: "close_new",
            body: form,
            ..Modal::default()
        })
    }
    fn table(&self, price: bool, words: Vec<String>) -> Result<Html> {
        let columns = if price {
            &self.price_columns
        } else {
            &self.columns
        };
        let mut rows = Vec::new();
        if price {
            for (p, row) in self.prices.iter().zip(&columns.rows) {
                rows.push(
                    row.clone()
                        .slot(
                            "effective_on",
                            Html::text(
                                &bilibi_datetime::DisplayContext::anonymous()
                                    .render_date(p.effective_on),
                            ),
                        )
                        .slot("currency", Html::text(&p.currency))
                        .slot(
                            "amount",
                            Html::text(&bilibi_locale::unit_price(p.amount, p.amount.scale())),
                        ),
                );
            }
        } else {
            for (p, row) in self.products.iter().zip(&columns.rows) {
                let href = format!("/products/{}", p.id);
                let id = p.id.to_string();
                let link = render(RecordLink {
                    workspace: self.framed,
                    kind: "core/product",
                    record_id: &id,
                    href: &href,
                    body: Html::text(&p.name),
                    class: "",
                })?;
                rows.push(
                    row.clone()
                        .slot("code", Html::text(&p.code))
                        .slot("name", link)
                        .slot(
                            "kind",
                            Html::text(if p.kind == "goods" {
                                "Goods"
                            } else {
                                "Service"
                            }),
                        )
                        .slot("base_unit", Html::text(&p.base_unit))
                        .slot("category", Html::text(p.category.as_deref().unwrap_or("—")))
                        .slot(
                            "status",
                            Html::text(if p.status == "active" {
                                "Active"
                            } else {
                                "Retired"
                            }),
                        ),
                );
            }
        }
        let counts = PageCounts::new(self.list.page, self.list.page_size, self.total);
        let mut table = columns
            .flex_table(if price { "product-prices" } else { "products" }, rows)
            .filtered(words)
            .pagination(Pagination::new("product-pagination", counts, &SIZES));
        if !price {
            table.sort_by = self.list.sort_by.as_deref();
            table.sort_dir = self.list.sort_dir;
        }
        table.caption = if price { "Selling prices" } else { "Products" };
        table.empty = Some(if price {
            TableEmpty::Content(Html::text(
                "No selling prices for this company. A missing price is not zero.",
            ))
        } else if self.list.has_filters() {
            TableEmpty::State(EmptyState::missing(
                "No products match. Create a product or change the filters.",
                "Change the search or filters.",
            ))
        } else {
            TableEmpty::State(EmptyState::missing(
                "No products yet",
                "Create your first product.",
            ))
        });
        render(Card {
            body: render(table)?,
            inner_class: "p-0",
            ..Card::default()
        })
    }
    fn facts(&self, p: &Product, words: &bilibi_grid::RecordWords) -> Result<Html> {
        let mut items = vec![Fact {
            title: words.field("code", "Code"),
            value: Html::text(&p.code),
            ..Fact::default()
        }];
        for (name, label, value, options) in [
            ("name", "Name", p.name.as_str(), vec![]),
            (
                "kind",
                "Kind",
                p.kind.as_str(),
                choices(&[("Goods", "goods"), ("Service", "service")]),
            ),
            ("base_unit", "Base unit", p.base_unit.as_str(), vec![]),
            (
                "category",
                "Category",
                p.category.as_deref().unwrap_or(""),
                vec![],
            ),
            (
                "status",
                "Status",
                p.status.as_str(),
                choices(&[("Active", "active"), ("Retired", "retired")]),
            ),
        ] {
            let label = words.field(name, label);
            let mut field =
                InlineField::new(format!("product-{name}"), name, label, value).version(p.version);
            field.editable = self.can_manage;
            field.allow_empty = name == "category";
            field.status = self.commits.get(name);
            if options.is_empty() {
                items.push(Fact {
                    title: label,
                    value: render(InlineEdit { field })?,
                    ..Fact::default()
                });
            } else {
                let editor = render(
                    Field::named(name)
                        .id(format!("product-{name}-choice"))
                        .kind(InputKind::Select)
                        .options(options)
                        .value(value)
                        .label(label),
                )?;
                items.push(Fact {
                    title: label,
                    value: render(InlineChoice {
                        field,
                        display: Html::text(if value == "goods" {
                            "Goods"
                        } else if value == "service" {
                            "Service"
                        } else if value == "active" {
                            "Active"
                        } else {
                            "Retired"
                        }),
                        editor,
                    })?,
                    ..Fact::default()
                });
            }
        }
        render(Card {
            title: "Product",
            body: render(Facts {
                items,
                ..Facts::default()
            })?,
            ..Card::default()
        })
    }
    fn price_form(&self) -> Result<Html> {
        let d = self.draft.as_ref();
        let field = |k: &str, label: &str| {
            Field::in_form("price", k)
                .id(format!("product-price-{k}"))
                .label(label)
                .value(d.and_then(|d| d.values.get(k)).cloned().unwrap_or_default())
                .errors(d.and_then(|d| d.errors.get(k)).cloned().unwrap_or_default())
        };
        let rows = vec![
            vec![
                render(
                    field("amount", "Amount per base unit")
                        .required()
                        .attr("inputmode", "decimal"),
                )?,
                render(
                    field("currency", "Currency")
                        .kind(InputKind::Select)
                        .options(self.currency_choices.clone())
                        .required(),
                )?,
            ],
            vec![render(
                field("effective_on", "Applies from")
                    .kind(InputKind::Date)
                    .required(),
            )?],
        ];
        let mut body = summary(
            "product-price",
            &d.map(|d| d.errors.clone()).unwrap_or_default(),
            None,
        )?;
        body.push(&render(Fields { rows })?);
        body.push(&render(
            Field::in_form("price", "selling_company")
                .kind(InputKind::Hidden)
                .value(self.company.map(|c| c.to_string()).unwrap_or_default()),
        )?);
        let actions = render(Button {
            button_type: "submit",
            body: Html::text("Add selling price"),
            working: "Adding…",
            ..Button::default()
        })?;
        render(Card {
            title: "New selling price",
            in_section: true,
            body: render(Form {
                id: "product-price-form",
                event: "add_price",
                body,
                actions,
                ..Form::default()
            })?,
            ..Card::default()
        })
    }
    async fn view(&self, db: &Db, scope: &Scope) -> Result<String> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "products").await?;

        let mut sections = Vec::new();
        let mut dialog = Html::EMPTY;
        let header = if let Some(p) = &self.product {
            sections.push(render(BackLink {
                href: "/products",
                title: "Products",
                ..BackLink::default()
            })?);
            sections.push(self.facts(p, &words)?);
            sections.push(render(SectionHeading {
                title: "Selling prices",
                description:
                    "Prices are per company and base unit, keeping earlier ones in history.",
                ..SectionHeading::default()
            })?);
            if self.company.is_some() {
                sections.push(self.table(true, Vec::new())?);
                if p.status == "retired" {
                    sections.push(render(EmptyState::missing(
                        "Retired product",
                        "Retired products keep earlier prices and cannot receive new ones.",
                    ))?);
                } else if self.company_archived {
                    sections.push(render(EmptyState::missing(
                        "Archived company",
                        "This company is archived, so its prices cannot change. Earlier prices stay readable.",
                    ))?);
                } else if !self.can_price {
                    sections.push(render(EmptyState::forbidden("add selling prices"))?);
                } else if self.currency_choices.is_empty() {
                    sections.push(render(EmptyState::missing("Selling currency", "The currency list is not installed. Ask your administrator to install it before adding a price."))?);
                } else {
                    sections.push(self.price_form()?);
                }
            } else {
                let mut empty = EmptyState::missing(
                    "Selling company",
                    if self.has_company {
                        "Choose a company in the desk switcher at the top of the page to see selling prices."
                    } else if self.can_manage_desks {
                        "Assign a desk in Users to see selling prices."
                    } else {
                        "You have no desk yet. Ask an administrator for a desk in a company."
                    },
                )
                .id("product-selling-company");
                if !self.has_company && self.can_manage_desks {
                    empty = empty.action(render(Button {
                        id: "product-selling-company-users",
                        href: "/users",
                        body: Html::text("Open Users"),
                        ..Button::default()
                    })?);
                }
                sections.push(render(empty)?);
            }
            render(Header {
                title: Html::text(&p.name),
                ..Header::default()
            })?
        } else {
            let filters = self.list.filters_form();
            let toolbar = FilterToolbar::new(
                "product-filters",
                vec![
                    ToolbarControl::search(
                        "product-search",
                        "search",
                        "Search products",
                        &filters["search"],
                        "Search by code or name…",
                    ),
                    ToolbarControl::select(
                        "product-status",
                        "status",
                        "Status",
                        &filters["status"],
                        choices(&[
                            ("All statuses", ""),
                            ("Active", "active"),
                            ("Retired", "retired"),
                        ]),
                    )
                    .grid_field("products.status"),
                    ToolbarControl::search(
                        "product-category",
                        "category",
                        "Category",
                        &filters["category"],
                        "Category…",
                    )
                    .grid_field("products.category"),
                ],
            );
            let filtered = toolbar.words();
            sections.push(render(toolbar)?);
            sections.push(self.table(false, filtered)?);
            if let Some(d) = &self.draft {
                dialog = self.create_form(d, &words)?;
            }
            let actions = if self.can_manage {
                render(CreateButton {
                    noun: "Product",
                    event: "new",
                    id: "product-new",
                    button_type: "button",
                    ..CreateButton::default()
                })?
            } else {
                Html::EMPTY
            };
            render(Header {
                title: Html::text("Products"),
                actions,
                ..Header::default()
            })?
        };
        let flash = if self.success {
            FlashMap {
                success: &self.flash,
                ..NO_FLASH
            }
        } else {
            FlashMap {
                error: &self.flash,
                ..NO_FLASH
            }
        };
        let id = self.id.map(|id| id.to_string()).unwrap_or_default();
        let panels = self.panels.iter().map(|p| p.id.clone()).collect();
        View {
            header,
            sections,
            dialog,
            flash,
            record_id: &id,
            variant: if self.id.is_some() {
                PageVariant::Detail
            } else {
                PageVariant::List
            },
            panels,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}
impl LiveState<Scope, Error> for State {
    fn panels(&self) -> Vec<PanelSpec> {
        self.panels.clone()
    }
    fn update<'a>(&'a mut self, r: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            // Refresh permissions before processing a stale page's events.
            self.load(r.db, r.scope).await?;
            match r.input {
                LiveInput::Refresh => {}
                LiveInput::Params(v) => {
                    self.list = ListState::parse(v, SPEC.clone()).map_err(|_| Error::Invalid)?;
                    self.initial_query = Some(v.clone());
                    self.reload = true;
                }
                LiveInput::Event(v) => self.event(r.db, r.scope, r.credential, v).await?,
            };
            if let Some(path) = self.redirect.take() {
                let flash = if self.redirect_error {
                    (StatusKind::Error, std::mem::take(&mut self.flash))
                } else {
                    (StatusKind::Success, "Product created.".into())
                };
                return Ok(LiveBody {
                    redirect: Some(path),
                    flash: Some(flash),
                    ..LiveBody::default()
                });
            }
            self.load(r.db, r.scope).await?;
            Ok(LiveBody {
                html: self.view(r.db, r.scope).await?,
                query: {
                    let mut q = self.list.to_params();
                    q.extend(if self.id.is_some() {
                        self.price_columns.params()
                    } else {
                        self.columns.params()
                    });
                    q
                },
                ..LiveBody::default()
            })
        })
    }
}
#[derive(Template)]
#[template(path = "product_page.html")]
struct View<'a> {
    header: Html,
    sections: Vec<Html>,
    dialog: Html,
    flash: FlashMap<'a>,
    record_id: &'a str,
    variant: PageVariant,
    panels: Vec<String>,
}
#[derive(Template)]
#[template(path = "product_fields.html")]
struct Fields {
    rows: Vec<Vec<Html>>,
}

fn permitted<T>(result: Result<T>) -> Result<bool> {
    match result {
        Ok(_) => Ok(true),
        Err(Error::Forbidden | Error::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The label the forms show for a field, so an error sentence names the field
/// as the person sees it.
fn label(field: &str) -> String {
    match field {
        "base_unit" => "Base unit".into(),
        "amount" => "Amount per base unit".into(),
        "effective_on" => "Applies from".into(),
        "selling_company" => "Selling company".into(),
        _ => field.replace('_', " "),
    }
}

fn summary(
    prefix: &str,
    errors: &BTreeMap<String, Vec<String>>,
    words: Option<&bilibi_grid::RecordWords>,
) -> Result<Html> {
    let mut summary = ErrorSummary::new(format!("{prefix}-errors"));
    for (field, messages) in errors {
        let default = label(field);
        let label = words.map_or(default.as_str(), |w| w.field(field, &default));
        for message in messages {
            summary.push(
                format!("{prefix}-{field}"),
                summary_sentence(label, message),
            );
        }
    }
    render(summary)
}

fn agent_columns<'a>(
    _client: &'a tokio_postgres::Client,
    _scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        // columns: PRODUCTS
        PageColumns::mount(views, "products", cols(false))
            .map(|columns| columns.with_database(&PRODUCTS))
            .map_err(|_| Error::Internal)
    })
}

bilibi_grid::contribute_page_metadata!(
    "core/product",
    "core/product.grid-page",
    "products",
    None,
    crate::VIEW,
    Some(|| SPEC.clone()),
    &[],
    None,
    agent_columns
);

fn agent_price_columns<'a>(
    client: &'a tokio_postgres::Client,
    scope: &'a Scope,
    views: Arc<bilibi_grid::PageViews>,
) -> bilibi_grid::PageColumnsFuture<'a> {
    Box::pin(async move {
        let company = scope.current_company().ok_or(Error::Forbidden)?;
        bilibi_company::authorize_work_target(client, scope, company.get(), crate::VIEW).await?;
        // columns: PRICES
        PageColumns::mount(views, "product-prices", cols(true))
            .map(|columns| columns.with_database(&PRICES))
            .map_err(|_| Error::Internal)
    })
}
bilibi_grid::contribute_page_metadata!(
    "core/product",
    "core/product.grid-price-page",
    "product-prices",
    None,
    crate::VIEW,
    None,
    &[],
    None,
    agent_price_columns
);
