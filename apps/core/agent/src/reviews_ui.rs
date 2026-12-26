//! Paged pending AI reviews (`/ai/reviews`), the bell's `AI reviews` To do
//! source, and the `core.agent.review.list` read operation. Every surface
//! enriches pending rows through one shared lookup: permitted record label via
//! `Records::resolve` under the reader's scope, app label from
//! `core_agent_connections`, and formatted time via `DisplayPolicy`.
use crate::web::Pages;
use bilibi_agent_api::{
    Channels, Definitions, Handler, Operation, OperationFuture, PendingReview, ReadHandler,
    Reviews, DEFINITIONS, SIGNED_IN,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayPolicy, Format, Precision, Rendered};
use bilibi_locale::Locales;
use bilibi_module_registry::{Contribution, Provenance, Services};
use bilibi_notifications::{NotificationBoundary, TodoFuture, TodoQuery, TodoRole, TodoSource};
use bilibi_records::{Records, Reference};
use bilibi_tenancy::{ClientIdentity, Scope, SelfReport};
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, Badge, BadgeKind, BuiltinColumn, ColumnType, EmptyState, FlexRow, FlexTable, Header,
    Html, Instant, ListColumns, ListSpec, ListState, Page as UiPage, PageCounts, PageVariant,
    Pagination, RecordLink, TableEmpty,
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, OnceLock},
};

pub const REVIEWS_PATH: &str = "/ai/reviews";
pub const LIST_REVIEWS: &str = "core.agent.review.list";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const DEFAULT_PAGE_SIZE: u64 = 25;

bilibi_table_columns::table_columns! { "core/agent",
    static REVIEWS = bilibi_table_columns::TableColumns::new("base_agent_api_reviews")
        .labels(&[
            ("agent_self_report", SelfReport::LABEL),
            ("client_identity", ClientIdentity::LABEL),
        ])
        .references(&[("connection_id", "core_agent_connections")])
        .shown(&[
            ("id", "review"),
            ("connection_id", "app"),
            ("status", "status"),
            ("created_at", "created"),
        ])
        .exclude(&[
            ("user_id", "Every row is the reader's own"),
            ("ended_at", "Pending reviews have not ended"),
            ("seq", "An internal key of the program"),
            ("erased_at", "An internal privacy marker"),
        ]);
}

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: DEFAULT_PAGE_SIZE,
        page_size_param: "per_page".into(),
        ..ListSpec::default()
    }
    .shared()
    .expect("ai reviews list spec")
});

#[derive(Clone)]
struct ReviewServices {
    access: Arc<crate::AgentAccess>,
    reviews: Arc<Reviews>,
    records: Arc<Records>,
    display: Arc<DisplayPolicy>,
    locales: Arc<Locales>,
}

static SERVICES: OnceLock<Arc<ReviewServices>> = OnceLock::new();

pub(crate) fn bind(
    services: &Services,
    access: Arc<crate::AgentAccess>,
) -> bilibi_module_registry::Result<()> {
    let shared = Arc::new(ReviewServices {
        access,
        reviews: services.get("base/agent_api.reviews")?,
        records: services.get(bilibi_records::SERVICE)?,
        display: services.get("base/datetime.display")?,
        locales: services.get("base/locale.locales")?,
    });
    SERVICES.set(shared.clone()).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate review services".into())
    })?;
    services
        .get::<NotificationBoundary>("base/notifications.sink")?
        .register_todos(Arc::new(ReviewTodos(shared)))?;
    Ok(())
}

struct EnrichedReview {
    id: String,
    heading: String,
    operation_title: String,
    entry_count: usize,
    status: String,
    record_label: Option<String>,
    record_path: Option<String>,
    record_kind: Option<String>,
    record_id: Option<String>,
    app: String,
    created: Rendered,
    created_iso: String,
}

fn scalar_id(value: Option<&Value>) -> Option<String> {
    let id = match value? {
        Value::Number(num) => num.to_string(),
        Value::String(text) => text.trim().to_owned(),
        _ => return None,
    };
    (!id.is_empty() && id.len() <= 64 && !id.contains('/')).then_some(id)
}

fn step_reference(records: &Records, key: &str, input: &Value) -> Option<Reference> {
    if let Some(kind) = records.kind_of_operation(key).map(|k| k.key) {
        let tail = kind.rsplit('.').next();
        let mut fields = vec!["id".to_owned()];
        if let Some(tail) = tail {
            fields.push(format!("{tail}_id"));
        }
        if kind == "core.company.company" {
            fields.push("organisation_id".to_owned());
        }
        if let Some(id) = fields
            .iter()
            .find_map(|field| scalar_id(input.get(field.as_str())))
        {
            return Some(Reference::new(kind, id));
        }
    }
    for (field, op_probe) in [
        ("company_id", "core.company.get"),
        ("organisation_id", "core.company.get"),
        ("person_id", "core.person.get"),
    ] {
        if let (Some(id), Some(kind)) = (
            scalar_id(input.get(field)),
            records.kind_of_operation(op_probe).map(|k| k.key),
        ) {
            return Some(Reference::new(kind, id));
        }
    }
    None
}

/// Returns a single target record reference when the review's steps identify one
/// existing record; multi-record batches return `None`.
fn review_target(records: &Records, operations: &Value) -> Option<Reference> {
    let steps = operations.as_array()?;
    let mut found: Option<Reference> = None;
    for step in steps {
        let Some(key) = step.get("key").and_then(Value::as_str) else {
            continue;
        };
        let Some(input) = step.get("input") else {
            continue;
        };
        let Some(reference) = step_reference(records, key, input) else {
            continue;
        };
        match &found {
            None => found = Some(reference),
            Some(prev) if prev == &reference => {}
            Some(_) => return None,
        }
    }
    found
}

fn review_error(err: bilibi_agent_api::Error) -> Error {
    match err {
        bilibi_agent_api::Error::Backend(err) => err,
        bilibi_agent_api::Error::Forbidden => Error::Forbidden,
        bilibi_agent_api::Error::NotFound => Error::NotFound,
        _ => Error::Internal,
    }
}

fn draft_company(row: &PendingReview) -> Option<&str> {
    let [step] = row.original_operations.as_array()?.as_slice() else {
        return None;
    };
    if step["key"] != "core.company.create" {
        return None;
    }
    step["input"]["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

async fn enrich_pending(
    db: &mut Db,
    scope: &Scope,
    svc: &ReviewServices,
    rows: Vec<PendingReview>,
) -> Result<Vec<EnrichedReview>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let conn_ids: Vec<i64> = rows
        .iter()
        .map(|row| row.connection_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let (apps, display) = {
        let client = db.get().await?;
        let app_rows = client
            .query(
                "SELECT id, COALESCE(NULLIF(btrim(display_label), ''), agent_id) FROM core_agent_connections WHERE id = ANY($1) AND COALESCE(acting_tenant_id,tenant_id)=$2 AND COALESCE(acting_user_id,user_id)=$3",
                &[&conn_ids, &scope.tenant(), &scope.user()],
            )
            .await?;
        let apps: HashMap<i64, String> = app_rows
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        let locale = svc.locales.resolve(&**client, scope, None).await?.locale;
        let display = svc.display.display(&**client, scope, None, locale).await?;
        (apps, display)
    };
    db.release();
    let targets: Vec<Option<Reference>> = rows
        .iter()
        .map(|row| review_target(&svc.records, &row.original_operations))
        .collect();
    let mut wanted: Vec<Reference> = Vec::new();
    for target in targets.iter().flatten() {
        if !wanted.contains(target) {
            wanted.push(target.clone());
        }
    }
    let resolved_map: HashMap<(String, String), (String, Option<String>)> = if wanted.is_empty() {
        HashMap::new()
    } else {
        svc.records
            .resolve(db, scope, &wanted)
            .await?
            .into_iter()
            .filter_map(|res| {
                let label = res.label?;
                Some(((res.reference.kind, res.reference.id), (label, res.path)))
            })
            .collect()
    };
    // A new company has no reference yet. Only the browser that may
    // open its card can see a draft name. Never pass draft text to another app.
    let mut visible_drafts = HashSet::new();
    if scope.channel() == bilibi_tenancy::Channel::Web {
        for id in rows
            .iter()
            .filter(|row| draft_company(row).is_some())
            .map(|row| row.connection_id)
            .collect::<HashSet<_>>()
        {
            if svc
                .access
                .review_claims(db, scope, id, scope.tenant(), scope.user())
                .await
                .is_ok()
            {
                visible_drafts.insert(id);
            }
        }
    }
    rows.into_iter()
        .zip(targets)
        .map(|(row, target)| {
            let draft = visible_drafts
                .contains(&row.connection_id)
                .then(|| draft_company(&row))
                .flatten()
                .map(str::to_owned);
            let entry_count = row
                .original_operations
                .as_array()
                .map_or(1, |items| items.len().max(1));
            let heading = if row.linked && entry_count > 1 {
                format!("{} (+{} more)", row.title, entry_count - 1)
            } else if entry_count > 1 {
                format!("{} ({entry_count})", row.title)
            } else {
                row.title.clone()
            };
            let (record_label, record_path, record_kind, record_id) = match target {
                Some(ref r) => match resolved_map.get(&(r.kind.clone(), r.id.clone())) {
                    Some((label, path)) => (
                        Some(label.clone()),
                        path.clone(),
                        Some(r.kind.clone()),
                        Some(r.id.clone()),
                    ),
                    None => (None, None, None, None),
                },
                None => (None, None, None, None),
            };
            let app = apps
                .get(&row.connection_id)
                .cloned()
                .unwrap_or_else(|| "AI app".to_owned());
            let ts = jiff::Timestamp::try_from(row.created_at).map_err(|_| Error::Internal)?;
            let created = display.render(ts, Format::DateTime, Precision::Minute);
            Ok(EnrichedReview {
                id: row.id,
                heading,
                operation_title: row.title,
                entry_count,
                status: row.status,
                record_label: record_label.or(draft),
                record_path,
                record_kind,
                record_id,
                app,
                created,
                created_iso: ts.to_string(),
            })
        })
        .collect()
}

struct ReviewTodos(Arc<ReviewServices>);

impl TodoSource for ReviewTodos {
    fn key(&self) -> &'static str {
        self.0.reviews.key()
    }
    fn role(&self) -> TodoRole {
        self.0.reviews.role()
    }
    fn label(&self) -> &'static str {
        self.0.reviews.label()
    }
    fn next_operation(&self) -> Option<&'static str> {
        Some(LIST_REVIEWS)
    }
    fn read<'a>(&'a self, db: &'a mut Db, scope: &'a Scope, query: TodoQuery) -> TodoFuture<'a> {
        Box::pin(async move {
            let mut batch = self.0.reviews.read(db, scope, query).await?;
            batch.see_all = Some(REVIEWS_PATH.into());
            if batch.items.is_empty() {
                return Ok(batch);
            }
            let preview = {
                let client = db.get().await?;
                self.0
                    .reviews
                    .list_pending(&**client, scope, batch.items.len() as i64, 0)
                    .await
                    .map_err(review_error)?
            };
            db.release();
            for item in enrich_pending(db, scope, &self.0, preview).await? {
                if let Some(row) = batch.items.iter_mut().find(|r| r.record_id == item.id) {
                    let record = item
                        .record_label
                        .map(|r| format!(" · {r}"))
                        .unwrap_or_default();
                    row.title = format!("{}{record} · {}", item.heading, item.app);
                    if scope.agent().is_some() {
                        row.title.push_str(&format!(" · {}", item.created.text));
                    }
                }
            }
            Ok(batch)
        })
    }
}

fn builtins() -> Vec<BuiltinColumn> {
    let mut created = BuiltinColumn::new("created", "Created");
    created.kind = ColumnType::Datetime;
    vec![
        BuiltinColumn::new("review", "Review"),
        BuiltinColumn::new("record", "Record"),
        BuiltinColumn::new("app", "App"),
        BuiltinColumn::new("status", "Status"),
        created,
    ]
}

fn parse_list(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)
}

fn render_fragment(rendered: askama::Result<Html>) -> Result<Html> {
    rendered.map_err(|_| Error::Internal)
}

pub(crate) struct ReviewsListPage {
    pages: Pages,
    list: ListState,
    columns: ListColumns,
    framed: bool,
}

impl ReviewsListPage {
    pub(crate) fn new(pages: Pages, query: &HashMap<String, String>, framed: bool) -> Result<Self> {
        Ok(Self {
            pages,
            list: parse_list(query)?,
            // columns: REVIEWS
            columns: ListColumns::mount("ai-reviews-list", builtins())
                .map_err(|_| Error::Internal)?,
            framed,
        })
    }

    pub(crate) async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let svc = ReviewServices {
            access: self.pages.access.clone(),
            reviews: self.pages.reviews.clone(),
            records: self.pages.records.clone(),
            display: self.pages.display.clone(),
            locales: self.pages.locales.clone(),
        };
        let header = render_fragment(Html::render(&Header {
            title: Html::text("AI reviews"),
            ..Default::default()
        }))?;
        if scope.impersonator().is_some() {
            let empty = render_fragment(Html::render(
                &EmptyState::missing(
                    "AI reviews belong to the account holder",
                    "Stop viewing as another person to open your own AI reviews.",
                )
                .id("ai-reviews-impersonating"),
            ))?;
            let mut body = header;
            body.push(&empty);
            return Html::render(&UiPage {
                id: "ai-reviews-page",
                variant: PageVariant::List,
                body,
                ..Default::default()
            })
            .map(|html| html.to_string())
            .map_err(|_| Error::Internal);
        }
        let (total, found) = {
            let client = db.get().await?;
            let total = self
                .pages
                .reviews
                .count_pending(&**client, scope)
                .await
                .map_err(review_error)?;
            self.list
                .clamp_to_last_page(total.div_ceil(self.list.page_size), true);
            let limit = i64::try_from(self.list.page_size).map_err(|_| Error::Invalid)?;
            let offset = i64::try_from(self.list.offset()).map_err(|_| Error::Invalid)?;
            let found = self
                .pages
                .reviews
                .list_pending(&**client, scope, limit, offset)
                .await
                .map_err(review_error)?;
            (total, found)
        };
        db.release();
        let enriched = enrich_pending(db, scope, &svc, found).await?;
        let mut rows = Vec::with_capacity(enriched.len());
        for item in enriched {
            let href = format!("{REVIEWS_PATH}/{}", item.id);
            let review_link = render_fragment(Html::render(&RecordLink {
                workspace: false,
                kind: "core/agent",
                record_id: &item.id,
                href: &href,
                class: "font-medium text-link hover:underline",
                body: Html::text(&item.heading),
            }))?;
            let record_cell = match (&item.record_label, &item.record_path) {
                (Some(label), Some(path)) => {
                    let kind = item
                        .record_kind
                        .as_deref()
                        .and_then(|k| k.split('.').next().zip(k.split('.').nth(1)))
                        .map(|(a, b)| format!("{a}/{b}"))
                        .unwrap_or_else(|| "core/company".into());
                    let rid = item.record_id.as_deref().unwrap_or("");
                    render_fragment(Html::render(&RecordLink {
                        workspace: self.framed,
                        kind: &kind,
                        record_id: rid,
                        href: path,
                        class: "text-link hover:underline",
                        body: Html::text(label),
                    }))?
                }
                (Some(label), None) => Html::text(label),
                (None, _) => Html::EMPTY,
            };
            let (badge_kind, status_label) = if item.status == "refused" {
                (BadgeKind::Warning, "Needs changes")
            } else {
                (BadgeKind::Neutral, "Waiting")
            };
            let status_badge = render_fragment(Html::render(&Badge {
                kind: badge_kind,
                body: Html::text(status_label),
                ..Default::default()
            }))?;
            let mut row = FlexRow::new(&item.id)
                .slot("review", review_link)
                .slot("record", record_cell)
                .slot("app", Html::text(&item.app))
                .slot("status", status_badge);
            row.cells.insert(
                "created".into(),
                bilibi_ui::flex_table::Cell::instant(Instant::new(
                    &item.created.iso,
                    &item.created.text,
                    &item.created.company,
                    &item.created.utc,
                    item.created.mode.as_str(),
                )),
            );
            row.dom_id = Some(format!("ai-review-{}", item.id));
            rows.push(row);
        }
        let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
        REVIEWS.load(db, scope, &mut self.columns, ids).await?;
        let mut views = self.columns.flex_columns();
        if let Some(created) = views.iter_mut().find(|col| col.id == "created") {
            created.kind = bilibi_ui::flex_table::ColumnKind::Field;
        }
        let counts = PageCounts::new(self.list.page, self.list.page_size, total);
        let mut table = FlexTable::new("ai-reviews-list", views, rows)
            .phone_columns(&["record", "app", "created"])
            .pagination(Pagination::new(
                "ai-reviews-pagination",
                counts,
                &PAGE_SIZES,
            ));
        self.columns.apply_to(&mut table);
        table.empty = Some(TableEmpty::State(
            EmptyState::missing("No pending AI reviews", "").id("ai-reviews-empty"),
        ));
        let mut body = header;
        body.push(&render_fragment(Html::render(&table))?);
        Html::render(&UiPage {
            id: "ai-reviews-page",
            variant: PageVariant::List,
            body,
            ..Default::default()
        })
        .map(|html| html.to_string())
        .map_err(|_| Error::Internal)
    }

    fn handle_event(&mut self, value: &Value) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.list.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.list.put_page(get("page")),
            "grid" => {
                self.columns.handle(
                    &params::string_values_checked(value, params::FIELD_LIMIT)
                        .map_err(Error::refused)?,
                );
            }
            "clear-flash" => {}
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}

impl LiveState<Scope, Error> for ReviewsListPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.list = parse_list(values)?,
                LiveInput::Event(value) => self.handle_event(value)?,
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?,
                query: self.list.to_params(),
                ..LiveBody::default()
            })
        })
    }

    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.reviews.watch_pages()]
    }
}

struct ListPendingReviews;

impl ReadHandler for ListPendingReviews {
    fn owner(&self) -> &'static str {
        "core/agent"
    }
    fn on_unit(&self) -> bool {
        true
    }
    fn call_unit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let svc = SERVICES.get().ok_or(Error::Internal)?;
            let page = input["page"].as_i64().unwrap_or(1).max(1);
            let page_size = input["page_size"]
                .as_i64()
                .unwrap_or(DEFAULT_PAGE_SIZE as i64)
                .clamp(1, 100);
            if scope.impersonator().is_some() {
                return Ok(json!({
                    "page": page,
                    "page_size": page_size,
                    "count": 0,
                    "has_more": false,
                    "next_page": Value::Null,
                    "path": REVIEWS_PATH,
                    "reviews": [],
                })
                .into());
            }
            let offset = page.saturating_sub(1).saturating_mul(page_size);
            let (total, found) = {
                let client = db.get().await.map_err(Error::from)?;
                let total = svc.reviews.count_pending(&**client, scope).await?;
                let found = svc
                    .reviews
                    .list_pending(&**client, scope, page_size, offset)
                    .await?;
                (total, found)
            };
            db.release();
            let enriched = enrich_pending(db, scope, svc, found).await?;
            let shown_end = (offset as u64).saturating_add(enriched.len() as u64);
            let has_more = shown_end < total;
            let next_page = has_more.then(|| page + 1);
            Ok(json!({
                "page": page,
                "page_size": page_size,
                "count": total,
                "has_more": has_more,
                "next_page": next_page,
                "path": REVIEWS_PATH,
                "reviews": enriched.into_iter().map(|item| {
                    let mut entry = json!({
                        "review_id": item.id,
                        "title": item.heading,
                        "operation_title": item.operation_title,
                        "entry_count": item.entry_count,
                        "status": item.status,
                        "app": item.app,
                        "created_at": item.created_iso,
                        "created_label": item.created.text,
                        "path": format!("{REVIEWS_PATH}/{}", item.id),
                    });
                    if let Some(record) = item.record_label {
                        entry["record"] = json!(record);
                    }
                    if let Some(record_path) = item.record_path {
                        entry["record_path"] = json!(record_path);
                    }
                    entry
                }).collect::<Vec<_>>(),
            })
            .into())
        })
    }
}

fn list_input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "page": {"type": "integer", "minimum": 1, "maximum": 1000000},
            "page_size": {"type": "integer", "minimum": 1, "maximum": 100}
        }
    })
}

fn list_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "page": {"type": "integer"},
            "page_size": {"type": "integer"},
            "count": {"type": "integer"},
            "has_more": {"type": "boolean"},
            "next_page": {"type": "integer", "nullable": true},
            "path": {"type": "string"},
            "reviews": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "review_id": {"type": "string"},
                        "title": {"type": "string"},
                        "operation_title": {"type": "string"},
                        "entry_count": {"type": "integer"},
                        "status": {"type": "string"},
                        "record": {"type": "string"},
                        "record_path": {"type": "string"},
                        "app": {"type": "string"},
                        "created_at": {"type": "string", "description": "UTC."},
                        "created_label": {"type": "string"},
                        "path": {"type": "string"}
                    }
                }
            }
        }
    })
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        "core/agent.reviews",
        Provenance { module: "core/agent", source: file!(), line: line!() },
        &Definitions {
            operations: &[Operation {
                key: LIST_REVIEWS,
                title: "Pending AI reviews",
                summary: "List pending AI reviews waiting for you, newest first, with each review link, permitted record label, app and time.",
                keywords: &["review", "reviews", "pending", "to do", "todo", "waiting", "ai review", "pending reviews"],
                capability: SIGNED_IN,
                input: list_input_schema,
                output: list_output_schema,
                handler: Handler::Read(&ListPendingReviews),
                channels: Channels::Every,
                step_up: &[],
            }],
            guides: &[],
        },
    )
}
