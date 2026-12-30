//! The home panel "Recently opened": records the signed-in person viewed or
//! changed, newest first. Names follow the reader's own permission.
use crate::Records;
use askama::Template;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::*, params, BuiltinColumn, EmptyState, FlexRow, FlexTable, Html, ListColumns,
    SectionHeading, TableEmpty,
};
use std::{collections::HashSet, sync::Arc};

bilibi_table_columns::table_columns! { "base/records",
    static RECENTS = bilibi_table_columns::TableColumns::new("record_recents")
        .key(&["user_id", "record_kind", "record_id"])
        .labels(&[("opened_at", "Opened")])
        .shown(&[("record_id", "record"), ("record_kind", "record")])
        .exclude(&[("user_id", "Every row is the reader's own")]);
}

pub const SERVICE: &str = "base/records.dashboard";
const SHOW: usize = 8;

pub struct Pages {
    records: Arc<Records>,
    /// Where each account's arrangement of a list is kept.
    views: Arc<bilibi_grid::PageViews>,
}
impl Pages {
    pub(crate) fn new(records: Arc<Records>, views: Arc<bilibi_grid::PageViews>) -> Self {
        Self { records, views }
    }
}

struct Panel {
    records: Arc<Records>,
    args: PanelArgs,
    cache: PanelCache,
    columns: KeptColumns,
    framed: bool,
}

impl Panel {
    fn new(
        records: Arc<Records>,
        views: Arc<bilibi_grid::PageViews>,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Self> {
        Ok(Self {
            records,
            args: PanelArgs::from_request(request)?,
            cache: PanelCache::default(),
            // columns: RECENTS
            columns: KeptColumns::later(
                views.clone(),
                "base-records-recents",
                ListColumns::mount(
                    "recently-opened",
                    vec![BuiltinColumn::new("record", "Record")],
                )
                .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            framed: request.framed,
        })
    }

    async fn drawn(&mut self, db: &mut Db, scope: &Scope) -> Result<Html> {
        self.columns.ready(db, scope).await?;
        let opened = {
            let client = db.get().await?;
            self.records.recently_opened(&**client, scope).await?
        };
        let resolved = self.records.resolve(db, scope, &opened).await?;
        let mut rows = Vec::new();
        let mut keys = Vec::new();
        let mut listed = HashSet::new();
        for item in resolved {
            if item.label.is_none()
                || !listed.insert((item.reference.kind.clone(), item.id.clone()))
            {
                continue;
            }
            if rows.len() == SHOW {
                break;
            }
            let mut shown = item;
            if self.args.editing {
                shown.path = None;
            }
            let id = format!("{}-{}", shown.reference.kind, shown.id);
            keys.push((
                id.clone(),
                bilibi_table_columns::composite(&[
                    &scope.user(),
                    &shown.reference.kind,
                    &shown.reference.id,
                ]),
            ));
            let pill = render(shown.pill(format!("recently-opened-{id}"), self.framed))?;
            let kind = self.records.kind_noun_title(&shown.reference.kind);
            rows.push(FlexRow::new(&id).slot("record", render(RecentEntry { pill, kind: &kind })?));
        }
        let mut body = render(SectionHeading {
            id: "recently-opened-heading",
            title: "Recently opened",
            ..SectionHeading::default()
        })?;
        RECENTS
            .load_keyed(db, scope, &mut self.columns, keys)
            .await?;
        if rows.is_empty() {
            body.push(&render(bilibi_ui::Card {
                id: "recently-opened-empty-card",
                body: render(
                    EmptyState::missing(
                        "Nothing opened yet.",
                        "Open a company, contact or other record to see it here.",
                    )
                    .id("recently-opened-empty"),
                )?,
                ..bilibi_ui::Card::default()
            })?);
        } else {
            let mut table = FlexTable::new("recently-opened", self.columns.flex_columns(), rows)
                .phone_columns(&["record"]);
            self.columns.apply_to(&mut table);
            table.caption = "Recently opened";
            table.framed = false;
            table.empty = Some(TableEmpty::Content(render(
                EmptyState::missing(
                    "Nothing opened yet.",
                    "Open a company, contact or other record to see it here.",
                )
                .id("recently-opened-empty"),
            )?));
            body.push(&render(table)?);
        }
        let id = self.args.id();
        render(Shell { id: &id, body })
    }
}

fn render(template: impl Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"<span class="inline-flex min-w-0 max-w-full flex-wrap items-center gap-x-2 gap-y-0.5">{{ pill }}{% if !kind.is_empty() %}<span class="shrink-0 text-xs font-normal text-ink-muted">{{ kind }}</span>{% endif %}</span>"#,
    ext = "html"
)]
struct RecentEntry<'a> {
    pill: Html,
    kind: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ body }}</div>"#,
    ext = "html"
)]
struct Shell<'a> {
    id: &'a str,
    body: Html,
}

impl Page<Scope, Error> for Pages {
    fn title(&self, _: &str) -> Option<&'static str> {
        None
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = Panel::new(self.records.clone(), self.views.clone(), &request)?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            Ok(PageBody {
                html: body.html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            request.scope.ok_or(Error::Unauthorized)?;
            Ok(Some(Box::new(Panel::new(
                self.records.clone(),
                self.views.clone(),
                &request,
            )?) as Box<dyn LiveState<Scope, Error>>))
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                if value["type"].as_str() != Some("grid") {
                    return Err(Error::Invalid);
                }
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns
                    .handle(request.db, request.scope, &values)
                    .await;
            } else if let Some(html) = self.cache.fresh(&self.args) {
                return Ok(LiveBody {
                    html: html.to_owned(),
                    rows: 1,
                    ..LiveBody::default()
                });
            }
            let html = self.drawn(request.db, request.scope).await?;
            Ok(LiveBody {
                html: self.cache.store(html.to_string()),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}

// On for every signed-in person. Saved grids gained these panels from
// base-dashboard-001-home-panels.
inventory::submit! {
    crate::Contribution::new(
        bilibi_module_registry::contributions::EMBEDS,
        "base/records.dashboard-recently-opened",
        bilibi_module_registry::Provenance {
            module: "base/records",
            source: file!(),
            line: line!(),
        },
        &bilibi_module_registry::contributions::Embed {
            slot: "dashboard.recently-opened",
            context: bilibi_module_registry::contributions::EmbedContext::Dashboard,
            service: SERVICE,
            operation: "recent",
            access: bilibi_module_registry::contributions::Access::SignedIn,
        },
    )
}
bilibi_dashboard::contribute!(
    "base/records",
    bilibi_dashboard::Widget::new(
        "recently-opened",
        "Recently opened",
        "base/records.dashboard-recently-opened"
    )
    .order(6)
    .on_default_home()
    .refresh(60_000)
);
