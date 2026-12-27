//! Each panel renders one root element matching `PanelArgs::id()`, reads through
//! `PanelCache`, and withholds links while `args.editing` is true.
use crate::{
    web::{render, revision_link, Region, INDEX},
    GapQuery, Knowledge, Search,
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
    IconContext, SectionHeading,
};
use serde_json::Value;
use std::sync::Arc;

pub const SERVICE: &str = "core/knowledge.dashboard";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Search,
    Unanswered,
}

impl Kind {
    fn from_operation(op: &str) -> Option<Self> {
        match op {
            "search" => Some(Self::Search),
            "unanswered" => Some(Self::Unanswered),
            _ => None,
        }
    }

    fn title(self) -> &'static str {
        match self {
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
    query: String,
    cache: PanelCache,
}

impl DashboardPanel {
    fn article_link(&self, id: i64, revision_id: i64, title: &str) -> Result<Html> {
        if self.args.editing {
            return Ok(Html::text(title));
        }
        revision_link(id, revision_id, title, false)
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
                Kind::Search => INDEX,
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
            Kind::Search => {
                self.render_search(db, scope, &mut body).await?;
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

    async fn render_search(&self, db: &mut Db, scope: &Scope, body: &mut Html) -> Result<()> {
        let anchor = self.args.id();
        if !self.args.editing {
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
                        self.article_link(hit.article_id, hit.id, &hit.title)?,
                        Html::text(&hit.language),
                    ],
                })?);
            }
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
