//! Six `/dashboard` panels for `core/knowledge`:
//! 1. `knowledge-most-useful`: top published articles by usefulness votes
//! 2. `knowledge-usefulness`: overall vote share and lowest-rated articles
//! 3. `knowledge-other-languages`: published translations in non-default languages
//! 4. `knowledge-categories`: folder-by-folder browse of published categories
//! 5. `knowledge-search`: search published articles on Home
//! 6. `knowledge-unanswered`: top open unanswered questions by ask count
//!
//! Each panel renders one root element matching `PanelArgs::id()`, reads through
//! `PanelCache`, and withholds links while `args.editing` is true.
use crate::{
    web::{article_link, render, Region, INDEX},
    Category, GapQuery, Knowledge, Search,
};

use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::Services;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageFuture,
        PageRequest,
    },
    params, status_badge, BadgeKind, Button, Card, Cluster, Field, Form, Html, IconButton,
    IconContext, SectionHeading, StatItem, StatStrip,
};
use serde_json::Value;
use std::sync::Arc;

pub const SERVICE: &str = "core/knowledge.dashboard";
const FEW: usize = 3;
const MANY: usize = 10;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Useful,
    Usefulness,
    Languages,
    Categories,
    Search,
    Unanswered,
}

impl Kind {
    fn from_operation(op: &str) -> Option<Self> {
        match op {
            "useful" => Some(Self::Useful),
            "usefulness" => Some(Self::Usefulness),
            "languages" => Some(Self::Languages),
            "categories" => Some(Self::Categories),
            "search" => Some(Self::Search),
            "unanswered" => Some(Self::Unanswered),
            _ => None,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Useful => "Most useful knowledge articles",
            Self::Usefulness => "Knowledge article usefulness",
            Self::Languages => "Knowledge articles in other languages",
            Self::Categories => "Knowledge categories and articles",
            Self::Search => "Knowledge search",
            Self::Unanswered => "Unanswered knowledge questions",
        }
    }
}

#[derive(Clone)]
pub struct Panels {
    owner: Arc<Knowledge>,
}

impl Panels {
    pub fn new(s: &Services) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            owner: s.get(crate::SERVICE)?,
        })
    }
}

impl Page<Scope, Error> for Panels {
    fn render<'a>(&'a self, _request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async { Err(Error::NotFound) })
    }

    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let args = PanelArgs::from_request(&request)?;
            let kind = Kind::from_operation(request.operation).ok_or(Error::NotFound)?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(DashboardPanel {
                owner: self.owner.clone(),
                kind,
                args,
                more: false,
                current_category: None,
                query: String::new(),
                cache: PanelCache::default(),
            });
            Ok(Some(state))
        })
    }
}

struct DashboardPanel {
    owner: Arc<Knowledge>,
    kind: Kind,
    args: PanelArgs,
    more: bool,
    current_category: Option<i64>,
    query: String,
    cache: PanelCache,
}

impl DashboardPanel {
    fn article_link(&self, id: i64, title: &str) -> Result<Html> {
        if self.args.editing {
            return Ok(Html::text(title));
        }
        article_link(id, title, false)
    }

    fn nav_button(&self, id_suffix: &str, event: &str, value: &str, label: &str) -> Result<Html> {
        if self.args.editing {
            return Ok(Html::text(label));
        }
        render(Button {
            id: &format!("{}-{id_suffix}", self.args.id()),
            button_type: "button",
            event,
            name: "value",
            value,
            body: Html::text(label),
            ..Button::default()
        })
    }

    async fn render_panel(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let anchor = self.args.id();
        let heading_id = format!("{anchor}-heading");
        let mut actions = Html::EMPTY;
        if !self.args.editing {
            let target_href = match self.kind {
                Kind::Unanswered => "/knowledge?tab=unanswered",
                Kind::Languages => "/knowledge?tab=languages",
                _ => INDEX,
            };
            actions.push(&render(IconButton {
                id: &format!("{anchor}-open"),
                href: target_href,
                context: IconContext::Inline,
                ..IconButton::new("arrow-right", "Open knowledge")
            })?);
        }

        let mut body = render(SectionHeading {
            id: &heading_id,
            title: self.kind.title(),
            actions,
            ..SectionHeading::default()
        })?;

        match self.kind {
            Kind::Useful => {
                let limit = if self.more { MANY } else { FEW + 1 };
                let items = self.owner.most_useful(db, scope, limit).await?;
                if items.is_empty() {
                    body.push(&Html::text("No published articles yet."));
                } else {
                    let take_n = if self.more { MANY } else { FEW };
                    let mut rows = Vec::new();
                    for rev in items.iter().take(take_n) {
                        let side =
                            status_badge(BadgeKind::Plain, &format!("{} useful", rev.useful_count));
                        rows.push(render(Cluster {
                            parts: vec![self.article_link(rev.article_id, &rev.title)?, side],
                        })?);
                    }
                    body.push(&render(crate::web::Stack { parts: rows })?);
                    if !self.more && items.len() > FEW {
                        body.push(&self.nav_button("more", "kb_more", "1", "Show more")?);
                    } else if self.more {
                        body.push(&self.nav_button("less", "kb_more", "0", "Show fewer")?);
                    }
                }
            }
            Kind::Usefulness => {
                let summary = self.owner.usefulness(db, scope).await?;
                let total_votes = summary.useful_votes + summary.not_useful_votes;
                let pct = if total_votes > 0 {
                    format!("{}%", (summary.useful_votes * 100) / total_votes)
                } else {
                    "—".into()
                };
                body.push(&render(StatStrip {
                    id: &format!("{anchor}-stats"),
                    title: "",
                    href: "",
                    items: vec![
                        StatItem::number("Published", summary.published_articles.to_string()),
                        StatItem::number("Views", summary.total_views.to_string()),
                        StatItem::text("Useful share", pct),
                    ],
                })?);
                let lowest = self.owner.least_useful(db, scope, FEW).await?;
                if !lowest.is_empty() {
                    let mut rows = Vec::new();
                    for rev in &lowest {
                        rows.push(render(Cluster {
                            parts: vec![
                                self.article_link(rev.article_id, &rev.title)?,
                                status_badge(
                                    BadgeKind::Warning,
                                    &format!("{} not useful", rev.not_useful_count),
                                ),
                            ],
                        })?);
                    }
                    body.push(&render(crate::web::Stack { parts: rows })?);
                }
            }
            Kind::Languages => {
                let others = self
                    .owner
                    .published_other_languages(db, scope, MANY)
                    .await?;
                if others.is_empty() {
                    body.push(&Html::text("No translations published yet."));
                } else {
                    let mut rows = Vec::new();
                    for item in &others {
                        let mut side = Html::text(&item.language);
                        if item.outdated {
                            side.push(&Html::text(" "));
                            side.push(&status_badge(BadgeKind::Warning, "Needs review"));
                        }
                        rows.push(render(Cluster {
                            parts: vec![self.article_link(item.article_id, &item.title)?, side],
                        })?);
                    }
                    body.push(&render(crate::web::Stack { parts: rows })?);
                }
            }
            Kind::Categories | Kind::Search => {
                self.render_explore(db, scope, &mut body).await?;
            }
            Kind::Unanswered => {
                let gaps = self
                    .owner
                    .gaps(
                        db,
                        scope,
                        &GapQuery {
                            status: Some("open".into()),
                            page: 1,
                            page_size: 5,
                            ..GapQuery::default()
                        },
                    )
                    .await?;
                if gaps.rows.is_empty() {
                    body.push(&Html::text("No unanswered questions."));
                } else {
                    let mut rows = Vec::new();
                    for g in &gaps.rows {
                        rows.push(render(Cluster {
                            parts: vec![
                                Html::text(&g.sample_question),
                                status_badge(BadgeKind::Warning, &format!("Asked {}", g.ask_count)),
                            ],
                        })?);
                    }
                    body.push(&render(crate::web::Stack { parts: rows })?);
                }
            }
        }

        let card = render(Card {
            id: &format!("{anchor}-card"),
            role: "region",
            labelledby: &heading_id,
            body,
            ..Card::default()
        })?;
        Ok(render(Region {
            id: &anchor,
            target: true,
            body: card,
        })?
        .to_string())
    }

    async fn render_explore(&self, db: &mut Db, scope: &Scope, body: &mut Html) -> Result<()> {
        let anchor = self.args.id();
        if self.kind == Kind::Search && !self.args.editing {
            let field = render(
                Field::in_form("kbsearch", "text")
                    .id(format!("{anchor}-text"))
                    .label("Search published articles")
                    .value(&self.query)
                    .attr("data-debounce", "250")
                    .autocomplete("off"),
            )?;
            let actions = if self.query.is_empty() {
                Html::EMPTY
            } else {
                self.nav_button("clear", "kb_clear", "", "Clear")?
            };
            body.push(&render(Form {
                id: &format!("{anchor}-form"),
                event: "kb_search",
                change: true,
                body: field,
                actions,
                ..Form::default()
            })?);
        }

        if self.kind == Kind::Search {
            if self.query.trim().is_empty() {
                return Ok(());
            }
            let found = self
                .owner
                .discover(
                    db,
                    scope,
                    &Search {
                        text: self.query.clone(),
                        published_only: true,
                        page: 1,
                        page_size: 10,
                        ..Search::default()
                    },
                )
                .await?;
            if found.rows.is_empty() {
                body.push(&Html::text("No matching published articles."));
            } else {
                let mut rows = Vec::new();
                for hit in &found.rows {
                    rows.push(render(Cluster {
                        parts: vec![
                            self.article_link(hit.article_id, &hit.title)?,
                            Html::text(&hit.language),
                        ],
                    })?);
                }
                body.push(&render(crate::web::Stack { parts: rows })?);
            }
            return Ok(());
        }

        let categories: Vec<Category> = {
            let client = db.get().await?;
            let fresh = self.owner.fresh(&**client, scope, crate::VIEW).await?;
            crate::categories::categories_on(&**client, &fresh, "internal")
                .await?
                .into_iter()
                .filter(|c| c.published_count > 0)
                .collect()
        };
        let here = self
            .current_category
            .filter(|id| categories.iter().any(|c| c.id == *id));

        if let Some(cur_id) = here {
            let mut crumbs = vec![self.nav_button("root", "kb_open", "", "All categories")?];
            if let Some(cat) = categories.iter().find(|c| c.id == cur_id) {
                crumbs.push(Html::text(&cat.name));
            }
            body.push(&render(Cluster { parts: crumbs })?);
        }

        let mut rows = Vec::new();
        for folder in categories.iter().filter(|c| c.parent_id == here) {
            rows.push(render(Cluster {
                parts: vec![
                    self.nav_button(
                        &format!("cat-{}", folder.id),
                        "kb_open",
                        &folder.id.to_string(),
                        &folder.name,
                    )?,
                    status_badge(
                        BadgeKind::Plain,
                        &format!("{} published", folder.published_count),
                    ),
                ],
            })?);
        }

        let articles = self
            .owner
            .published_in_category(db, scope, here, MANY)
            .await?;
        for rev in &articles {
            rows.push(render(Cluster {
                parts: vec![
                    self.article_link(rev.article_id, &rev.title)?,
                    Html::text(&rev.language),
                ],
            })?);
        }

        if rows.is_empty() {
            body.push(&Html::text("No published articles yet."));
        } else {
            body.push(&render(crate::web::Stack { parts: rows })?);
        }
        Ok(())
    }

    fn handle_event(&mut self, value: &Value) -> Result<()> {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or(Error::Invalid)?;
        match kind {
            "kb_more" => {
                self.more = value["value"].as_str() == Some("1");
            }
            "kb_open" => {
                let raw = value["value"].as_str().unwrap_or("");
                self.current_category = if raw.is_empty() {
                    None
                } else {
                    Some(
                        raw.parse::<i64>()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or(Error::Invalid)?,
                    )
                };
            }
            "kb_search" => {
                let form = params::form_values_checked(value, "kbsearch", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.query = form
                    .get("text")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
            }
            "kb_clear" => {
                self.query.clear();
            }
            _ => return Err(Error::Invalid),
        }
        self.cache = PanelCache::default();
        Ok(())
    }
}

impl LiveState<Scope, Error> for DashboardPanel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {
                    if let Some(html) = self.cache.fresh(&self.args) {
                        return Ok(LiveBody {
                            html: html.to_owned(),
                            ..LiveBody::default()
                        });
                    }
                }
                LiveInput::Event(value) => self.handle_event(value)?,
                LiveInput::Params(_) => return Err(Error::Invalid),
            }
            let rendered = self.render_panel(request.db, request.scope).await?;
            Ok(LiveBody {
                html: self.cache.store(rendered),
                ..LiveBody::default()
            })
        })
    }
}
