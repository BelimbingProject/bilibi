//! Signed-in customer Help. The Knowledge module README documents page and download access.
use crate::{
    web::{render, Region},
    CustomerArticle, CustomerDiscovery, CustomerQuery, Knowledge,
};

use bilibi_database::{Db, Error, Result};
use bilibi_media::FileStream;
use bilibi_module_registry::Services;
use bilibi_portal::{GateFuture, PortalMenuCheck};
use bilibi_tenancy::PortalScope;
use bilibi_ui::{
    download::{Download, DownloadFuture, DownloadRequest},
    flex_table::Cell,
    list_state::{Filter as ListFilter, InvalidPageSize, ListSpec, ListState, FILTERS_FORM},
    page::*,
    params, ActionLink, BackLink, BuiltinColumn, Button, ButtonVariant, Card, Choice, Cluster,
    EmptyState, Field, FilterToolbar, FlexRow, FlexTable, Form, Header, Html, ListColumns,
    Markdown, PageCounts, PageVariant, Pagination, SectionHeading, TableEmpty, ToolbarControl,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

pub const SERVICE: &str = "core/knowledge.portal";
pub const FILES_SERVICE: &str = "core/knowledge.portal_files";
pub const HELP_PATH: &str = "/portal/help";
pub const MENU_ITEM: &str = "portal.help";

pub fn portal_article_path(id: i64) -> String {
    format!("{HELP_PATH}/articles/{id}")
}

pub fn portal_file_path(article_id: i64, public_id: &str) -> String {
    format!("{HELP_PATH}/articles/{article_id}/files/{public_id}")
}

pub struct PortalHelpVisibility;
pub static VISIBILITY: PortalHelpVisibility = PortalHelpVisibility;

impl PortalMenuCheck for PortalHelpVisibility {
    fn visible<'a>(
        &'a self,
        db: &'a Db,
        services: &'a Services,
        portal: &'a PortalScope,
    ) -> GateFuture<'a> {
        Box::pin(async move {
            let Ok(owner) = services.get::<Knowledge>(crate::SERVICE) else {
                return Ok(false);
            };
            owner.portal_visible(db, portal).await
        })
    }
}

static PORTAL_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: vec![25, 50],
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            ("category".into(), ListFilter::string("")),
            ("language".into(), ListFilter::string("")),
        ]),
        omit_blank: vec!["search".into(), "category".into(), "language".into()],
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("portal help list spec")
});

pub struct PortalPages(pub Arc<Knowledge>);

impl Page<PortalScope, Error> for PortalPages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "list" => Some("Help"),
            _ => None,
        }
    }

    fn render<'a>(&'a self, request: PageRequest<'a, PortalScope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation == "article" {
                let page = PortalHelpArticle::new(self.0.clone(), request.path)?;
                let (article, vote) = page.load(request.db, portal).await?;
                // Count the navigation, never a socket mount or a later revision.
                let _ = self
                    .0
                    .portal_record_view(request.db, portal, page.article_id, article.revision_id)
                    .await;
                return Ok(PageBody {
                    html: page.render_article(&article, vote)?.to_string(),
                    live: true,
                    title: Some(article.title),
                });
            }
            let mut state = self
                .state(
                    request.db,
                    portal,
                    request.operation,
                    request.path,
                    request.query,
                )
                .await?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope: portal,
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

    fn mount<'a>(
        &'a self,
        request: PageRequest<'a, PortalScope>,
    ) -> MountFuture<'a, PortalScope, Error> {
        Box::pin(async move {
            let portal = request.scope.ok_or(Error::Unauthorized)?;
            Ok(Some(
                self.state(
                    request.db,
                    portal,
                    request.operation,
                    request.path,
                    request.query,
                )
                .await?,
            ))
        })
    }
}

impl PortalPages {
    async fn state(
        &self,
        db: &mut Db,
        portal: &PortalScope,
        operation: &str,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
    ) -> Result<Box<dyn LiveState<PortalScope, Error>>> {
        Ok(match operation {
            "list" => Box::new(PortalHelpList::new(self.0.clone(), query)?),
            "article" => {
                let page = PortalHelpArticle::new(self.0.clone(), path)?;
                let client = db.get().await?;
                self.0
                    .portal_revision_id(&**client, portal, page.article_id)
                    .await?;
                Box::new(page)
            }
            "home_panel" => Box::new(PortalHomeSearch::new(self.0.clone(), path)?),
            _ => return Err(Error::NotFound),
        })
    }
}

struct PortalHomeSearch {
    knowledge: Arc<Knowledge>,
    anchor: String,
}

impl PortalHomeSearch {
    fn new(knowledge: Arc<Knowledge>, path: &HashMap<String, String>) -> Result<Self> {
        let anchor = path.get("panel").ok_or(Error::Invalid)?;
        if anchor.is_empty()
            || anchor.len() > 100
            || !anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            knowledge,
            anchor: anchor.clone(),
        })
    }

    async fn view(&self, db: &Db, portal: &PortalScope) -> Result<Html> {
        if !self.knowledge.portal_visible(db, portal).await? {
            return Err(Error::NotFound);
        }
        let anchor = &self.anchor;
        let heading_id = format!("{anchor}-heading");
        let actions = render(ActionLink {
            id: &format!("{anchor}-browse"),
            href: HELP_PATH,
            body: Html::text("Browse all"),
            ..ActionLink::default()
        })?;
        let mut body = render(SectionHeading {
            id: &heading_id,
            title: "Search help",
            actions,
            ..SectionHeading::default()
        })?;
        let field = render(
            Field::in_form("help", "search")
                .id(format!("{anchor}-input"))
                .label("How can we help?"),
        )?;
        let submit = render(Button {
            id: &format!("{anchor}-submit"),
            button_type: "submit",
            variant: ButtonVariant::Primary,
            body: Html::text("Search"),
            ..Button::default()
        })?;
        body.push(&render(Form {
            id: &format!("{anchor}-form"),
            event: "search_help",
            body: field,
            actions: submit,
            ..Form::default()
        })?);
        let card = render(Card {
            id: &format!("{anchor}-card"),
            role: "region",
            labelledby: &heading_id,
            body,
            ..Card::default()
        })?;
        render(Region {
            id: anchor,
            target: true,
            body: card,
        })
    }
}

impl LiveState<PortalScope, Error> for PortalHomeSearch {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, PortalScope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                if value.get("type").and_then(Value::as_str) != Some("search_help") {
                    return Err(Error::Invalid);
                }
                let form = params::form_values_checked(value, "help", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let q = form.get("search").map_or("", String::as_str).trim();
                let dest = if q.is_empty() {
                    HELP_PATH.to_owned()
                } else {
                    let enc: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
                    format!("{HELP_PATH}?search={enc}")
                };
                return Ok(LiveBody {
                    redirect: Some(dest),
                    ..LiveBody::default()
                });
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?.to_string(),
                ..LiveBody::default()
            })
        })
    }
}

struct PortalHelpList {
    knowledge: Arc<Knowledge>,
    list: ListState,
    columns: ListColumns,
}

impl PortalHelpList {
    fn new(knowledge: Arc<Knowledge>, query: &HashMap<String, String>) -> Result<Self> {
        let list = ListState::parse(query, PORTAL_SPEC.clone()).map_err(|_| Error::Invalid)?;
        Ok(Self {
            knowledge,
            list,
            // no table: a customer sees published customer help articles only, never internal revision fields
            columns: ListColumns::mount(
                "portal-help",
                vec![
                    BuiltinColumn::new("title", "Article"),
                    BuiltinColumn::new("summary", "Summary"),
                ],
            )
            .map_err(|_| Error::Internal)?,
        })
    }

    async fn discover(&self, db: &mut Db, portal: &PortalScope) -> Result<CustomerDiscovery> {
        let category_id = {
            let raw = self.list.filters["category"].trim();
            if raw.is_empty() {
                None
            } else {
                Some(
                    raw.parse::<i64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or(Error::Invalid)?,
                )
            }
        };
        let chosen_lang = self.list.filters["language"].trim();
        let base_query = CustomerQuery {
            text: self.list.search.chars().take(200).collect(),
            category_id,
            language: match chosen_lang {
                "" => None,
                code => Some(code.to_owned()),
            },
            page: i64::try_from(self.list.page).unwrap_or(1).max(1),
            page_size: i64::try_from(self.list.page_size).unwrap_or(25),
        };

        self.knowledge
            .search_portal(db, portal, &base_query, false)
            .await
    }

    async fn view(&mut self, db: &mut Db, portal: &PortalScope) -> Result<LiveBody> {
        let mut found = self.discover(db, portal).await?;
        if found.articles.is_empty() && self.list.page > 1 {
            let requested = self.list.page;
            self.list.page = 1;
            found = self.discover(db, portal).await?;
            self.list.page = requested;
            self.list.clamp_to_last_page(
                found.total.unsigned_abs().div_ceil(self.list.page_size),
                true,
            );
            if self.list.page > 1 {
                found = self.discover(db, portal).await?;
            }
        }
        let langs = self.knowledge.portal_languages(db, portal).await?;
        let active_cats: Vec<_> = found
            .categories
            .iter()
            .filter(|c| c.published_count > 0)
            .collect();

        let mut controls = vec![ToolbarControl::search(
            "portal-help-search",
            "search",
            "Search help articles",
            &self.list.search,
            "Search help articles",
        )];
        if !active_cats.is_empty() || !self.list.filters["category"].is_empty() {
            let mut opts = vec![Choice::new("All topics", "")];
            for c in &active_cats {
                opts.push(Choice::new(&c.name, c.id.to_string()));
            }
            controls.push(ToolbarControl::select(
                "portal-help-category",
                "category",
                "Topic",
                &self.list.filters["category"],
                opts,
            ));
        }
        if langs.len() > 1 || !self.list.filters["language"].is_empty() {
            let mut opts = vec![Choice::new("All languages", "")];
            for (code, name) in &langs {
                opts.push(Choice::new(format!("{name} ({code})"), code));
            }
            controls.push(ToolbarControl::select(
                "portal-help-language",
                "language",
                "Language",
                &self.list.filters["language"],
                opts,
            ));
        }

        let filtered = !self.list.search.trim().is_empty()
            || !self.list.filters["category"].is_empty()
            || !self.list.filters["language"].is_empty();

        let mut body = render(Header {
            title: Html::text("Help"),
            ..Header::default()
        })?;
        body.push(&render(FilterToolbar::new(
            "portal-help-filters",
            controls,
        ))?);

        let rows = found
            .articles
            .iter()
            .map(|a| {
                Ok(FlexRow::new(a.article_id.to_string())
                    .slot(
                        "title",
                        render(ActionLink {
                            id: &format!("portal-help-article-{}", a.article_id),
                            href: &portal_article_path(a.article_id),
                            body: Html::text(&a.title),
                            ..ActionLink::default()
                        })?,
                    )
                    .cell(
                        "summary",
                        Cell::text(if a.summary.is_empty() {
                            "—"
                        } else {
                            &a.summary
                        }),
                    ))
            })
            .collect::<Result<Vec<_>>>()?;

        let total = u64::try_from(found.total.max(0)).unwrap_or(0);
        let counts = PageCounts::new(self.list.page, self.list.page_size, total);
        let mut table =
            FlexTable::new("portal-help-table", self.columns.flex_columns(), rows).pagination(
                Pagination::new("portal-help-pager", counts, &PORTAL_SPEC.page_sizes),
            );
        self.columns.apply_to(&mut table);
        table.event = "help_grid";
        table.caption = "Help articles";
        table.framed = false;
        table.empty = Some(if filtered {
            TableEmpty::State(EmptyState::missing("No matching help articles", ""))
        } else {
            TableEmpty::State(EmptyState::missing(
                "No help articles yet",
                "Try again later.",
            ))
        });

        body.push(&render(Card {
            id: "portal-help-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);

        let html = render(bilibi_ui::Page {
            id: "portal-help-page",
            variant: PageVariant::List,
            body,
            ..bilibi_ui::Page::default()
        })?
        .to_string();

        Ok(LiveBody {
            html,
            query: self.list.to_params(),
            rows: found.articles.len(),
            ..LiveBody::default()
        })
    }
}

impl LiveState<PortalScope, Error> for PortalHelpList {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, PortalScope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Params(query) => {
                    self.list =
                        ListState::parse(query, PORTAL_SPEC.clone()).map_err(|_| Error::Invalid)?;
                }
                LiveInput::Event(value) => match value.get("type").and_then(Value::as_str) {
                    Some("filters") => {
                        self.list.apply_filters(
                            &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                                .map_err(Error::refused)?,
                        );
                    }
                    Some("page") => self
                        .list
                        .put_page(value.get("page").and_then(Value::as_str)),
                    Some("help_grid") => {
                        let vals = params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?;
                        self.columns.handle(&vals);
                    }
                    _ => return Err(Error::Invalid),
                },
                LiveInput::Refresh => {}
            }
            self.view(request.db, request.scope).await
        })
    }
}

struct PortalHelpArticle {
    knowledge: Arc<Knowledge>,
    article_id: i64,
}

impl PortalHelpArticle {
    fn new(knowledge: Arc<Knowledge>, path: &HashMap<String, String>) -> Result<Self> {
        let article_id =
            params::positive_id(path.get("id").map(String::as_str)).ok_or(Error::NotFound)?;
        Ok(Self {
            knowledge,
            article_id,
        })
    }

    async fn load(
        &self,
        db: &mut Db,
        portal: &PortalScope,
    ) -> Result<(CustomerArticle, Option<bool>)> {
        let client = db.get().await?;
        let article = self
            .knowledge
            .portal_article_on(&**client, portal, self.article_id)
            .await?;
        let vote = crate::ratings::customer_vote(&**client, portal, article.revision_id).await?;
        Ok((article, vote))
    }

    fn render_article(&self, article: &CustomerArticle, vote: Option<bool>) -> Result<Html> {
        let actions = render(BackLink {
            id: "portal-help-back",
            href: HELP_PATH,
            title: "Back to help",
            ..BackLink::default()
        })?;
        let mut body = render(Header {
            title: Html::text(&article.title),
            actions,
            ..Header::default()
        })?;

        let content = if article.body_markdown.trim().is_empty() {
            Html::text(&article.summary)
        } else {
            render(Markdown::new(&article.body_markdown))?
        };

        let yes_variant = if vote == Some(true) {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        };
        let no_variant = if vote == Some(false) {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        };
        let yes_val = if vote == Some(true) { "clear" } else { "yes" };
        let no_val = if vote == Some(false) { "clear" } else { "no" };

        let vote_bar = render(Cluster {
            parts: vec![
                Html::text("Did this answer your question?"),
                render(Button {
                    id: "portal-help-rate-yes",
                    button_type: "button",
                    variant: yes_variant,
                    event: "portal_rate",
                    name: "vote",
                    data_key: &article.revision_id.to_string(),
                    value: yes_val,
                    working: "Saving…",
                    body: Html::text("Yes"),
                    ..Button::default()
                })?,
                render(Button {
                    id: "portal-help-rate-no",
                    button_type: "button",
                    variant: no_variant,
                    event: "portal_rate",
                    name: "vote",
                    data_key: &article.revision_id.to_string(),
                    value: no_val,
                    working: "Saving…",
                    body: Html::text("No"),
                    ..Button::default()
                })?,
            ],
        })?;
        let content = render(crate::web::Stack {
            parts: vec![content, vote_bar],
        })?;

        body.push(&render(Card {
            id: "portal-help-article-card",
            body: content,
            ..Card::default()
        })?);

        if !article.files.is_empty() {
            let mut files_body = render(SectionHeading {
                id: "portal-help-files-heading",
                title: "Downloads",
                count: Some(article.files.len()),
                ..SectionHeading::default()
            })?;
            let links: Vec<Html> = article
                .files
                .iter()
                .map(|f| {
                    render(ActionLink {
                        id: &format!("portal-help-file-{}", f.public_id),
                        icon: "arrow-down-tray",
                        href: &portal_file_path(article.article_id, &f.public_id),
                        title: &format!("Download {}", f.name),
                        body: Html::text(&f.name),
                        ..ActionLink::default()
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            files_body.push(&render(Cluster { parts: links })?);
            body.push(&render(Card {
                id: "portal-help-files-card",
                role: "region",
                labelledby: "portal-help-files-heading",
                body: files_body,
                ..Card::default()
            })?);
        }

        render(bilibi_ui::Page {
            id: "portal-help-article-page",
            variant: PageVariant::Detail,
            body,
            ..bilibi_ui::Page::default()
        })
    }
}

impl LiveState<PortalScope, Error> for PortalHelpArticle {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, PortalScope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut notice = None;
            if let LiveInput::Event(value) = request.input {
                if value.get("type").and_then(Value::as_str) != Some("portal_rate") {
                    return Err(Error::Invalid);
                }
                let revision_id = value["key"]
                    .as_str()
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                let vote = match value["vote"].as_str().unwrap_or("") {
                    "yes" => Some(true),
                    "no" => Some(false),
                    "clear" => None,
                    _ => return Err(Error::Invalid),
                };
                match self
                    .knowledge
                    .portal_rate(
                        request.db,
                        request.scope,
                        self.article_id,
                        Some(revision_id),
                        vote,
                    )
                    .await
                {
                    Ok(_) => {}
                    Err(Error::Refused(_)) => {
                        notice = Some((
                            bilibi_ui::StatusKind::Error,
                            "The article changed. Read it again before voting.".into(),
                        ))
                    }
                    Err(error) => return Err(error),
                }
            }
            let (article, vote) = self.load(request.db, request.scope).await?;
            Ok(LiveBody {
                notice,
                html: self.render_article(&article, vote)?.to_string(),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}

/// `/portal/help/articles/{id}/files/{public_id}`: streams clean private
/// attachments on current, published, unexpired `external` help articles to a
/// signed-in portal customer.
pub struct PortalFiles(pub Arc<Knowledge>);

impl Download<PortalScope, Error, FileStream> for PortalFiles {
    fn serve<'a>(
        &'a self,
        request: DownloadRequest<'a, PortalScope>,
    ) -> DownloadFuture<'a, Error, FileStream> {
        Box::pin(async move {
            let article_id = request
                .path
                .get("id")
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|v| *v > 0)
                .ok_or(Error::NotFound)?;
            let public_id = request
                .path
                .get("public_id")
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(Error::NotFound)?;
            self.0
                .open_portal_file(request.db, request.scope, article_id, public_id)
                .await
        })
    }
}
